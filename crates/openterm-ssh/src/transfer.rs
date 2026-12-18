//! Data transfers own a pool slot across reconnects. A direct session (used by
//! standalone callers) can retry a subsystem but must never redial a terminal.
use super::*;
use russh_sftp::client::error::Error;
use russh_sftp::protocol::{Packet, StatusCode};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

pub enum TransferSession<'a> {
    Direct(&'a RusshSession),
    Pooled(&'a mut DataConnection),
}

impl TransferSession<'_> {
    pub async fn upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        progress: mpsc::Sender<u64>,
        stop: Arc<AtomicU8>,
    ) -> Result<u64, SshError> {
        self.run(true, local, remote, progress, stop).await
    }
    pub async fn download_file(
        &mut self,
        remote: &str,
        local: &Path,
        progress: mpsc::Sender<u64>,
        stop: Arc<AtomicU8>,
    ) -> Result<u64, SshError> {
        self.run(false, local, remote, progress, stop).await
    }

    async fn run(
        &mut self,
        upload: bool,
        local: &Path,
        remote: &str,
        progress: mpsc::Sender<u64>,
        stop: Arc<AtomicU8>,
    ) -> Result<u64, SshError> {
        let mut backoff = TRANSFER_RETRY_BACKOFF;
        for attempt in 1..=TRANSFER_ATTEMPTS {
            let outcome = async {
                let session: &RusshSession = match self {
                    Self::Direct(s) => s,
                    Self::Pooled(data) => {
                        if attempt > 1 {
                            data.reconnect().await?;
                        }
                        data.session()
                    }
                };
                if upload {
                    session
                        .upload_attempt(local, remote, progress.clone(), stop.clone())
                        .await
                } else {
                    session
                        .download_attempt(remote, local, progress.clone(), stop.clone())
                        .await
                }
            }
            .await;
            match outcome {
                Err(e)
                    if attempt < TRANSFER_ATTEMPTS
                        && stop.load(Ordering::Relaxed) == 0
                        && (e.is_transient() || matches!(e, SshError::Connection(_))) =>
                {
                    tokio::time::sleep(backoff).await;
                    if stop.load(Ordering::Relaxed) != 0 {
                        return Err(e);
                    }
                    backoff = (backoff * 2).min(TRANSFER_RETRY_BACKOFF_MAX);
                }
                result => return result,
            }
        }
        unreachable!()
    }
}

// Never infer prefix identity from length. Check every byte, including holes
// from out-of-order writes and equal-size leftovers from another version.
pub(super) async fn verified_prefix(
    raw: &RawSftpSession,
    handle: &str,
    local: &Path,
    len: u64,
    stop: &AtomicU8,
) -> Result<u64, SshError> {
    let mut file = tokio::fs::File::open(local).await?;
    let mut buf = vec![0u8; TRANSFER_CHUNK as usize];
    let mut offset = 0;
    while offset < len {
        if stop.load(Ordering::Relaxed) != 0 {
            return Ok(offset);
        }
        let want = (len - offset).min(TRANSFER_CHUNK) as u32;
        let data = raw.read(handle, offset, want).await?.data;
        if data.is_empty() || data.len() > want as usize {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        file.read_exact(&mut buf[..data.len()]).await?;
        if buf[..data.len()] != data[..] {
            return Ok(0);
        }
        offset += data.len() as u64;
    }
    Ok(offset)
}

impl RusshSession {
    // russh-sftp can retain pending request senders after SSH has closed.
    // Observe closure independently so we needn't wait for the full deadline.
    pub(super) async fn transport_closed(&self) -> SshError {
        while !self.handle.is_closed() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        SshError::Io(std::io::ErrorKind::BrokenPipe.into())
    }

    pub(super) async fn upload_attempt(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress: mpsc::Sender<u64>,
        stop: Arc<AtomicU8>,
    ) -> Result<u64, SshError> {
        let _bulk = self
            .bulk_sem
            .acquire()
            .await
            .expect("bulk semaphore closed");
        let _slot = self
            .channel_sem
            .acquire()
            .await
            .expect("channel semaphore closed");
        tokio::select! {
            result = self.stream_upload(local_path, remote_path, progress,stop) => result,
            error = self.transport_closed() => Err(error),
        }
    }

    async fn stream_upload(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress: mpsc::Sender<u64>,
        stop: Arc<AtomicU8>,
    ) -> Result<u64, SshError> {
        let mut local = tokio::fs::File::open(local_path).await?;
        let total = local.metadata().await?.len();
        let channel = bounded(OP_TIMEOUT, async {
            let channel = self.handle.channel_open_session().await?;
            channel.request_subsystem(true, "sftp").await?;
            Ok(channel)
        })
        .await?;
        let raw = Arc::new(RawSftpSession::new_with_config(
            channel.into_stream(),
            Self::transfer_sftp_config(),
        ));
        let version = raw.init().await?;
        let supports = |key: &str| version.extensions.get(key).is_some_and(|v| v == "1");
        let chunk = if supports("limits@openssh.com") {
            let limit = raw.limits().await?.max_write_len;
            if limit == 0 {
                TRANSFER_CHUNK
            } else {
                limit.min(TRANSFER_CHUNK)
            }
        } else {
            32 * 1024
        };
        let part = format!("{remote_path}.part");
        let existing = match raw.lstat(&part).await {
            Ok(m) if m.attrs.is_symlink() || m.attrs.is_dir() => {
                return Err(SshError::Connection("unsafe upload temporary path".into()))
            }
            Ok(m) => m.attrs.size.unwrap_or(0),
            Err(Error::Status(s)) if s.status_code == StatusCode::NoSuchFile => 0,
            Err(e) => return Err(e.into()),
        };
        let resume = if existing > 0 && existing <= total {
            let reader = raw
                .open(&part, OpenFlags::READ, FileAttributes::empty())
                .await?
                .handle;
            let offset = verified_prefix(&raw, &reader, local_path, existing, &stop).await?;
            raw.close(reader).await?;
            offset
        } else {
            0
        };
        if stop.load(Ordering::Relaxed) != 0 {
            return Ok(resume);
        }
        let flags = if resume > 0 {
            OpenFlags::WRITE
        } else {
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE
        };
        let handle = raw
            .open(&part, flags, FileAttributes::empty())
            .await?
            .handle;
        local.seek(std::io::SeekFrom::Start(resume)).await?;
        let mut sent = resume;
        let mut confirmed = resume;
        let _ = progress.send(confirmed).await;
        // Raw WRITE goes through request() with a deadline. File::write_all
        // uses write_nowait and may wait forever for a lost acknowledgement.
        let mut pending = tokio::task::JoinSet::new();
        loop {
            while sent < total
                && pending.len() < TRANSFER_WRITE_WINDOW
                && stop.load(Ordering::Relaxed) == 0
            {
                let len = (total - sent).min(chunk);
                let mut bytes = vec![0; len as usize];
                local.read_exact(&mut bytes).await?;
                let (raw, handle, offset) = (raw.clone(), handle.clone(), sent);
                pending.spawn(async move {
                    raw.write(handle, offset, bytes).await?;
                    Ok::<u64, SshError>(len)
                });
                sent += len;
            }
            let Some(result) = pending.join_next().await else {
                break;
            };
            confirmed += result.map_err(std::io::Error::other)??;
            let _ = progress.send(confirmed).await;
        }
        if supports("fsync@openssh.com") {
            raw.fsync(&handle).await?;
        }
        let actual = raw.fstat(&handle).await?.attrs.size;
        raw.close(handle).await?;
        if actual != Some(confirmed) || local.metadata().await?.len() != total {
            return Err(std::io::Error::other("upload size changed").into());
        }
        if stop.load(Ordering::Relaxed) != 0 {
            return Ok(confirmed);
        }
        if supports("posix-rename@openssh.com") {
            // OpenSSH atomic replacement. Never unlink the previous good file.
            let mut payload = Vec::new();
            for path in [part.as_str(), remote_path] {
                payload.extend_from_slice(&(path.len() as u32).to_be_bytes());
                payload.extend_from_slice(path.as_bytes());
            }
            match raw.extended("posix-rename@openssh.com", payload).await? {
                Packet::Status(s) if s.status_code == StatusCode::Ok => (),
                Packet::Status(s) => return Err(Error::Status(s).into()),
                _ => return Err(Error::UnexpectedPacket.into()),
            }
        } else {
            raw.rename(part, remote_path).await?;
        }
        Ok(confirmed)
    }
}
