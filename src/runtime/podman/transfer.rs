//! File transfer on podman (ADR-0076 §8, architecture §14 "File transfer"): `GET` and `PUT
//! /containers/{id}/archive`, with the archive stat (`HEAD`, architecture §1.7) to refuse what
//! is not a regular file and to keep an existing file unless overwrite is asked for: podman's
//! `PUT` replaces one whatever the flags (§1.10).

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bollard::body_try_stream;
use bollard::errors::Error as BollardError;
use bollard::models::ContainerInspectResponse;
use bollard::query_parameters::{
    DownloadFromContainerOptionsBuilder, UploadToContainerOptionsBuilder,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tokio_util::io::ReaderStream;

use super::super::files::{PathStat, UploadFailure};
use super::super::transfer::{TarReader, UploadArchive};
use super::super::{
    ContainerId, ContainerInfo, Download, FileName, MountedVolume, ObjectKind, Operation,
    RuntimeError, TransferPath, TransferRefusal, Upload, Uploaded,
};
use super::{Call, PodmanRuntime};

/// Builds a refusal for a path.
type Refuse = fn(String) -> TransferRefusal;

impl PodmanRuntime {
    /// How long podman may take to answer an upload's `PUT`. It answers only once it has written
    /// the whole body, and bollard's client timeout ([`Self::TIMEOUT_SECS`]) runs until the
    /// answer, so the `PUT` gets a client of its own: an hour is 4 GiB at about 1.2 MB/s, while
    /// a local disk took 6.7 s for 3 GiB (architecture §1.10).
    pub(super) const UPLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
    /// How much of the source file one chunk of the upload's body holds.
    const UPLOAD_CHUNK: usize = 64 * 1024;

    /// [`ContainerRuntime::download`](super::super::ContainerRuntime::download): the archive
    /// stat first, so a missing path, a directory or a device is refused before anything is
    /// read; then the one file out of `GET …/archive`, as read.
    pub(super) async fn download_file(
        &self,
        id: &ContainerId,
        path: &TransferPath,
    ) -> Result<Download, RuntimeError> {
        self.running_container(id).await?;
        let missing: Refuse = |path| TransferRefusal::Missing { path };
        let directory: Refuse = |path| TransferRefusal::Directory { path };
        let not_regular: Refuse = |path| TransferRefusal::NotRegular { path };
        let refusal = match self.stat(id, path.as_ref(), Operation::Transfer).await? {
            PathStat::Missing | PathStat::Dangling { .. } => Some(missing),
            PathStat::Found { is_dir: true, .. } => Some(directory),
            // The link's own stat says only whether its target is a directory; its target's
            // says what else it is. `resolved` has every link followed.
            PathStat::Found {
                is_symlink: true,
                resolved,
                ..
            } => match self.stat(id, &resolved, Operation::Transfer).await? {
                PathStat::Missing | PathStat::Dangling { .. } => Some(missing),
                PathStat::Found { is_dir: true, .. } => Some(directory),
                PathStat::Found {
                    is_symlink: false,
                    special: false,
                    ..
                } => None,
                PathStat::Found { .. } => Some(not_regular),
            },
            PathStat::Found { special: true, .. } => Some(not_regular),
            PathStat::Found { .. } => None,
        };
        if let Some(refuse) = refusal {
            return Err(refuse(path.to_string()).into());
        }

        let options = DownloadFromContainerOptionsBuilder::new()
            .path(path.as_ref())
            .build();
        let container = id.to_string();
        let asked = path.to_string();
        let archive = self
            .docker
            .download_from_container(id.as_ref(), Some(options))
            .map(move |chunk| {
                chunk.map_err(|err| match err {
                    // Gone since the stat, or with its container.
                    BollardError::DockerResponseServerError {
                        status_code: 404, ..
                    } => TransferRefusal::Missing {
                        path: asked.clone(),
                    }
                    .into(),
                    other => Call::new(Operation::Transfer, ObjectKind::Container, &container)
                        .error(other),
                })
            })
            .boxed();
        let download = TarReader::open(archive, path.clone()).await?;
        tracing::debug!(container = %id, %path, size = download.size, "download started");
        Ok(download)
    }

    /// That the container runs, then the archive stat of the directory and of the file: a
    /// directory that is a file is refused, a missing one is fine (podman creates it); an
    /// existing directory at the target is refused, an existing file unless `overwrite`.
    /// Answers whether a file would be replaced.
    pub(super) async fn upload_target(
        &self,
        id: &ContainerId,
        dir: &TransferPath,
        name: &FileName,
        overwrite: bool,
    ) -> Result<bool, RuntimeError> {
        self.running_container(id).await?;
        let target = dir.join(name);
        let dir_exists = match self.stat(id, dir.as_ref(), Operation::Transfer).await? {
            PathStat::Missing => false,
            PathStat::Found { is_dir: true, .. } => true,
            PathStat::Found { .. } | PathStat::Dangling { .. } => {
                return Err(TransferRefusal::NotDirectory {
                    path: dir.to_string(),
                }
                .into());
            }
        };
        let existing = if dir_exists {
            self.stat(id, target.as_ref(), Operation::Transfer).await?
        } else {
            PathStat::Missing
        };
        match existing {
            PathStat::Missing => Ok(false),
            PathStat::Found { is_dir: true, .. } => Err(TransferRefusal::Directory {
                path: target.to_string(),
            }
            .into()),
            _ if overwrite => Ok(true),
            _ => Err(TransferRefusal::Exists {
                path: target.to_string(),
            }
            .into()),
        }
    }

    /// [`ContainerRuntime::upload`](super::super::ContainerRuntime::upload): the checks of
    /// [`Self::upload_target`], then `PUT …/archive?path=<dir>` with `copyUIDGID` and
    /// `noOverwriteDirNonDir`, the body read from disk as it is sent.
    pub(super) async fn upload_file(
        &self,
        id: &ContainerId,
        upload: &Upload,
    ) -> Result<Uploaded, RuntimeError> {
        let replaced = self
            .upload_target(id, &upload.dir, &upload.name, upload.overwrite)
            .await?;
        let target = upload.dir.join(&upload.name);

        let unreadable = |err: io::Error| RuntimeError::Api {
            operation: Operation::Transfer,
            message: format!("cannot read the file to upload as `{target}`: {err}"),
        };
        let file = tokio::fs::File::open(&upload.source)
            .await
            .map_err(unreadable)?;
        let size = file.metadata().await.map_err(unreadable)?.len();
        let mtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let archive = UploadArchive::new(&upload.name, size, mtime).map_err(unreadable)?;
        let body = archive.stream(ReaderStream::with_capacity(file, Self::UPLOAD_CHUNK));
        self.put_archive(id, &upload.dir, body, Self::UPLOAD_TIMEOUT)
            .await
            .map_err(|err| Self::upload_error(id, &target, err))?;
        tracing::debug!(container = %id, path = %target, size, replaced, "file uploaded");
        Ok(Uploaded {
            path: target,
            size,
            replaced,
        })
    }

    /// `PUT …/archive?path=<dir>` of a tar stream through a client whose timeout is `timeout`,
    /// since podman answers only once the whole body is written.
    pub(super) async fn put_archive(
        &self,
        id: &ContainerId,
        dir: &TransferPath,
        body: impl Stream<Item = io::Result<Bytes>> + Send + 'static,
        timeout: Duration,
    ) -> Result<(), BollardError> {
        let options = UploadToContainerOptionsBuilder::new()
            .path(dir.as_ref())
            .no_overwrite_dir_non_dir("true")
            .copy_uidgid("true")
            .build();
        self.docker
            .clone()
            .with_timeout(timeout)
            .upload_to_container(id.as_ref(), Some(options), body_try_stream(body))
            .await
    }

    /// A failed `PUT` as a [`RuntimeError`]: podman's own refusal of the path as
    /// [`TransferRefusal::Rejected`], reduced to its reason as ADR-0057's uploads are.
    fn upload_error(id: &ContainerId, target: &TransferPath, err: BollardError) -> RuntimeError {
        let call = Call::new(Operation::Transfer, ObjectKind::Container, id.as_ref());
        match err {
            BollardError::DockerResponseServerError {
                status_code: 500,
                ref message,
            } if !Call::mentions(message, &Call::NOT_RUNNING) => TransferRefusal::Rejected {
                path: target.to_string(),
                reason: UploadFailure(message).reason(),
            }
            .into(),
            BollardError::RequestTimeoutError => RuntimeError::Api {
                operation: Operation::Transfer,
                message: format!(
                    "container {id}: podman did not finish writing `{target}` within {} s",
                    Self::UPLOAD_TIMEOUT.as_secs()
                ),
            },
            other => call.error(other),
        }
    }

    /// [`ContainerRuntime::volume_at`](super::super::ContainerRuntime::volume_at).
    pub(super) async fn volume_of(
        &self,
        id: &ContainerId,
        path: &TransferPath,
    ) -> Result<Option<MountedVolume>, RuntimeError> {
        let inspected = self.inspect_for_transfer(id).await?;
        Ok(path.volume_in(Self::volumes(&inspected)))
    }

    /// The container's inspect, after checking that it is running.
    async fn running_container(&self, id: &ContainerId) -> Result<(), RuntimeError> {
        let inspected = self.inspect_for_transfer(id).await?;
        if ContainerInfo::from(inspected).state.is_running() {
            Ok(())
        } else {
            Err(RuntimeError::NotRunning {
                name: id.to_string(),
            })
        }
    }

    async fn inspect_for_transfer(
        &self,
        id: &ContainerId,
    ) -> Result<ContainerInspectResponse, RuntimeError> {
        self.docker
            .inspect_container(id.as_ref(), None)
            .await
            .map_err(|err| {
                Call::new(Operation::Transfer, ObjectKind::Container, id.as_ref()).error(err)
            })
    }

    /// The named volumes in a container's inspect `Mounts`, anonymous image volumes included.
    fn volumes(inspected: &ContainerInspectResponse) -> impl Iterator<Item = MountedVolume> + '_ {
        inspected
            .mounts
            .iter()
            .flatten()
            .filter(|mount| mount.typ.as_deref() == Some("volume"))
            .filter_map(|mount| {
                Some(MountedVolume {
                    name: mount.name.clone()?,
                    target: mount.destination.clone()?,
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::time::Instant;

    use futures_util::stream;

    use super::super::super::{ContainerRuntime, NetworkSpec, VolumeMount};
    use super::super::tests::{argv, running_sleeper, sh, spec_for, with_stack};
    use super::*;

    fn path(s: &str) -> TransferPath {
        s.parse().unwrap()
    }

    /// A cheap running checksum of a byte stream, word by word: SHA-256 of a GiB takes most of
    /// a minute in a debug build.
    #[derive(Default)]
    struct Checksum {
        acc: u64,
        /// Bytes of an unfinished word.
        partial: Vec<u8>,
        len: u64,
    }

    impl Checksum {
        fn update(&mut self, mut bytes: &[u8]) {
            self.len += bytes.len() as u64;
            if !self.partial.is_empty() {
                let take = (8 - self.partial.len()).min(bytes.len());
                self.partial.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
                if self.partial.len() == 8 {
                    let word = std::mem::take(&mut self.partial);
                    self.word(u64::from_le_bytes(word.try_into().unwrap()));
                }
            }
            let (words, rest) = bytes.as_chunks::<8>();
            for word in words {
                self.word(u64::from_le_bytes(*word));
            }
            self.partial.extend_from_slice(rest);
        }

        fn word(&mut self, word: u64) {
            self.acc = (self.acc.rotate_left(5) ^ word).wrapping_mul(0x0100_0000_01b3);
        }

        fn finish(mut self) -> (u64, u64) {
            let mut last = std::mem::take(&mut self.partial);
            if !last.is_empty() {
                last.resize(8, 0);
                self.word(u64::from_le_bytes(last.try_into().unwrap()));
            }
            (self.acc, self.len)
        }
    }

    /// A field of `/proc/self/status` in KiB (`VmRSS`, `VmHWM`).
    fn status_kib(field: &str) -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
            .and_then(|rest| rest.trim().trim_end_matches(" kB").parse().ok())
            .unwrap_or_else(|| panic!("no {field} in /proc/self/status"))
    }

    /// Writes `size` bytes of pseudo-random content to `file`, 1 MiB at a time, and returns
    /// their checksum.
    fn write_random(file: &mut std::fs::File, size: u64) -> (u64, u64) {
        let mut hasher = Checksum::default();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut chunk = vec![0u8; 1 << 20];
        let mut left = size;
        while left > 0 {
            for word in chunk.chunks_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                word.copy_from_slice(&state.to_le_bytes()[..word.len()]);
            }
            let len = left.min(chunk.len() as u64) as usize;
            file.write_all(&chunk[..len]).unwrap();
            hasher.update(&chunk[..len]);
            left -= len as u64;
        }
        file.flush().unwrap();
        hasher.finish()
    }

    /// A file over 1 GiB into a volume and back out, as a non-root container user: owner, mode,
    /// content and size as sent, and this process's peak memory stays within 128 MiB of where
    /// it started (`VmHWM`, reset through `/proc/self/clear_refs` before the transfer). A small
    /// file into a missing directory of the layer: created with the container's user as owner.
    #[tokio::test]
    async fn a_large_file_goes_both_ways_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let mount = VolumeMount::named(&stack, "data", "/data").unwrap();
            runtime.ensure_volume(mount.spec()).await.unwrap();
            let volume = mount.volume().to_owned();
            let checks = tokio::spawn({
                let runtime = runtime.clone();
                let stack = stack.clone();
                async move {
                    runtime
                        .ensure_network(&NetworkSpec::for_stack(&stack))
                        .await
                        .unwrap();
                    let mut spec = spec_for(stack.as_ref(), "db");
                    spec.command = Some(argv(&["sleep", "600"]));
                    spec.user = Some("1000:1000".into());
                    spec.volumes = vec![mount];
                    spec.stop_timeout = Duration::from_secs(1);
                    runtime.pull_image(&spec.image).await.unwrap();
                    let id = runtime.create_container(&spec).await.unwrap();
                    runtime.start(&id).await.unwrap();
                    large_round_trip(&runtime, &id).await;
                    into_the_layer(&runtime, &id).await;
                    runtime.remove(&id).await.unwrap();
                }
            })
            .await;
            runtime.remove_volume(&volume).await.unwrap();
            if let Err(err) = checks {
                std::panic::resume_unwind(err.into_panic());
            }
        })
        .await;
    }

    async fn large_round_trip(runtime: &PodmanRuntime, id: &ContainerId) {
        const SIZE: u64 = 1100 << 20;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("big.bin");
        let sent = write_random(&mut std::fs::File::create(&source).unwrap(), SIZE);

        let rss_before = status_kib("VmRSS");
        std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak RSS");
        let started = Instant::now();
        let upload = Upload {
            source: source.clone(),
            dir: path("/data"),
            name: "big.bin".parse().unwrap(),
            overwrite: false,
        };
        let uploaded = runtime.upload(id, &upload).await.unwrap();
        assert_eq!(
            uploaded,
            Uploaded {
                path: path("/data/big.bin"),
                size: SIZE,
                replaced: false
            }
        );
        let up = started.elapsed();
        std::fs::remove_file(&source).unwrap();

        let (code, out) = sh(runtime, id, "stat -c '%u:%g %a %s' /data/big.bin").await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(
            out.lines().next(),
            Some(format!("1000:1000 644 {SIZE}").as_str())
        );
        let volume = runtime.volume_at(id, &path("/data/big.bin")).await.unwrap();
        assert!(volume.is_some_and(|v| v.target == "/data" && v.name.ends_with("-data")));

        let started = Instant::now();
        let download = runtime.download(id, &path("/data/big.bin")).await.unwrap();
        assert_eq!((download.name.as_str(), download.size), ("big.bin", SIZE));
        let mut hasher = Checksum::default();
        let mut read = 0u64;
        let mut body = download.body;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.unwrap();
            read += chunk.len() as u64;
            hasher.update(&chunk);
        }
        assert_eq!(read, SIZE);
        assert_eq!(hasher.finish(), sent, "the content came back changed");
        let down = started.elapsed();

        let peak = status_kib("VmHWM");
        eprintln!(
            "1100 MiB up in {up:?}, down in {down:?}; RSS before {rss_before} KiB, peak during \
             the transfers {peak} KiB"
        );
        assert!(
            peak < rss_before + 128 * 1024,
            "peak RSS {peak} KiB, {rss_before} KiB before the transfers"
        );
    }

    async fn into_the_layer(runtime: &PodmanRuntime, id: &ContainerId) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("spool");
        std::fs::write(&source, b"hello\n").unwrap();
        let upload = Upload {
            source,
            dir: path("/tmp/new/deeper"),
            name: "hello.txt".parse().unwrap(),
            overwrite: false,
        };
        runtime.upload(id, &upload).await.unwrap();
        let (code, out) = sh(
            runtime,
            id,
            "stat -c '%u:%g %a' /tmp/new /tmp/new/deeper /tmp/new/deeper/hello.txt && \
             cat /tmp/new/deeper/hello.txt",
        )
        .await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(out, "1000:1000 755\n1000:1000 755\n1000:1000 644\nhello\n");
        let file = path("/tmp/new/deeper/hello.txt");
        assert_eq!(runtime.volume_at(id, &file).await.unwrap(), None);
    }

    /// Every refusal on real podman, a symbolic link read as its target under its own name, an
    /// existing file kept without overwrite and replaced with it, and a stopped container.
    #[tokio::test]
    async fn transfer_refusals_and_overwrite_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            let (code, out) = sh(
                &runtime,
                &id,
                "mkdir /tmp/d && echo old > /tmp/f && ln -s /tmp/f /tmp/l && ln -s /nope /tmp/dang \
                 && ln -s /tmp/d /tmp/dl",
            )
            .await;
            assert_eq!(code, 0, "{out}");
            let refused = |refusal: TransferRefusal| RuntimeError::Transfer(refusal);
            let download = |p: &'static str| {
                let runtime = runtime.clone();
                let id = id.clone();
                async move { runtime.download(&id, &path(p)).await }
            };
            for (p, refusal) in [
                (
                    "/tmp/d",
                    TransferRefusal::Directory {
                        path: "/tmp/d".into(),
                    },
                ),
                (
                    "/tmp/dl",
                    TransferRefusal::Directory {
                        path: "/tmp/dl".into(),
                    },
                ),
                (
                    "/dev/null",
                    TransferRefusal::NotRegular {
                        path: "/dev/null".into(),
                    },
                ),
                (
                    "/nope",
                    TransferRefusal::Missing {
                        path: "/nope".into(),
                    },
                ),
                (
                    "/tmp/dang",
                    TransferRefusal::Missing {
                        path: "/tmp/dang".into(),
                    },
                ),
            ] {
                assert_eq!(download(p).await.unwrap_err(), refused(refusal), "{p}");
            }
            let link = download("/tmp/l").await.unwrap();
            assert_eq!((link.name.as_str(), link.size), ("l", 4));
            let content: Vec<Bytes> = link.body.map(Result::unwrap).collect().await;
            assert_eq!(content.concat(), b"old\n");

            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("spool");
            std::fs::write(&source, b"new\n").unwrap();
            let upload = |dir: &str, name: &str, overwrite| Upload {
                source: source.clone(),
                dir: path(dir),
                name: name.parse().unwrap(),
                overwrite,
            };
            assert_eq!(
                runtime
                    .upload(&id, &upload("/tmp", "f", false))
                    .await
                    .unwrap_err(),
                refused(TransferRefusal::Exists {
                    path: "/tmp/f".into()
                })
            );
            assert_eq!(sh(&runtime, &id, "cat /tmp/f").await.1, "old\n");
            // The check alone decides the same, before any file is there to send.
            let check = |dir: &str, name: &str, overwrite| {
                let runtime = runtime.clone();
                let id = id.clone();
                let (dir, name) = (path(dir), name.parse::<FileName>().unwrap());
                async move { runtime.check_upload(&id, &dir, &name, overwrite).await }
            };
            assert_eq!(
                check("/tmp", "f", false).await.unwrap_err(),
                refused(TransferRefusal::Exists {
                    path: "/tmp/f".into()
                })
            );
            check("/tmp", "f", true).await.unwrap();
            check("/tmp/new/dir", "f", false).await.unwrap();
            assert_eq!(
                check("/tmp/f", "x", true).await.unwrap_err(),
                refused(TransferRefusal::NotDirectory {
                    path: "/tmp/f".into()
                })
            );
            let replaced = runtime
                .upload(&id, &upload("/tmp", "f", true))
                .await
                .unwrap();
            assert!(replaced.replaced);
            assert_eq!(sh(&runtime, &id, "cat /tmp/f").await.1, "new\n");
            assert_eq!(
                runtime
                    .upload(&id, &upload("/tmp/f", "x", true))
                    .await
                    .unwrap_err(),
                refused(TransferRefusal::NotDirectory {
                    path: "/tmp/f".into()
                })
            );
            assert_eq!(
                runtime
                    .upload(&id, &upload("/tmp", "d", true))
                    .await
                    .unwrap_err(),
                refused(TransferRefusal::Directory {
                    path: "/tmp/d".into()
                })
            );

            runtime.stop(&id, Duration::from_secs(1)).await.unwrap();
            assert!(matches!(
                download("/tmp/f").await,
                Err(RuntimeError::NotRunning { .. })
            ));
            assert!(matches!(
                runtime.upload(&id, &upload("/tmp", "g", false)).await,
                Err(RuntimeError::NotRunning { .. })
            ));
            runtime.remove(&id).await.unwrap();
            assert!(matches!(
                download("/tmp/f").await,
                Err(RuntimeError::NotFound {
                    kind: ObjectKind::Container,
                    ..
                })
            ));
        })
        .await;
    }

    /// Why the upload has a timeout of its own (architecture §1.10): bollard's client timeout
    /// runs until podman's answer, which comes only after the whole body. A body that pauses
    /// past a 1 s timeout fails; the same body under a longer one is written.
    #[tokio::test]
    async fn the_client_timeout_covers_the_whole_upload_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            let slow_body = |name: &str| {
                let content = Bytes::from_static(b"slow\n");
                let archive = UploadArchive::new(&name.parse().unwrap(), 5, 0).unwrap();
                let content = stream::once(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    Ok(content)
                });
                archive.stream(Box::pin(content))
            };
            let err = runtime
                .put_archive(&id, &path("/tmp"), slow_body("a"), Duration::from_secs(1))
                .await
                .unwrap_err();
            assert!(matches!(err, BollardError::RequestTimeoutError), "{err:?}");
            runtime
                .put_archive(&id, &path("/tmp"), slow_body("b"), Duration::from_secs(30))
                .await
                .unwrap();
            assert_eq!(sh(&runtime, &id, "cat /tmp/b").await.1, "slow\n");
        })
        .await;
    }
}
