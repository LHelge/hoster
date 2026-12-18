use std::io::Read;

use futures_util::stream;

use super::*;

fn path(s: &str) -> TransferPath {
    s.parse().unwrap()
}

/// A tar archive with one entry per `(name, type, content)`, as `tar` writes it (GNU headers,
/// long names as `././@LongLink` entries).
fn archive(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for &(name, kind, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        builder.append_data(&mut header, name, content).unwrap();
    }
    builder.into_inner().unwrap()
}

/// `bytes` as a stream of chunks of `size`.
fn chunked(bytes: Vec<u8>, size: usize) -> BoxStream<'static, Result<Bytes, RuntimeError>> {
    let chunks: Vec<_> = bytes
        .chunks(size)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    stream::iter(chunks).boxed()
}

async fn read_all(mut body: DownloadBody) -> Result<Vec<u8>, RuntimeError> {
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

async fn open(bytes: Vec<u8>, chunk: usize) -> Result<Download, RuntimeError> {
    TarReader::open(chunked(bytes, chunk), path("/data/x")).await
}

#[test]
fn transfer_paths_are_absolute_and_normalised() {
    assert_eq!(path("/data//dump/").as_ref(), "/data/dump");
    assert_eq!(path("/").as_ref(), "/");
    assert_eq!(path("///").as_ref(), "/");
    for bad in ["", "data", "./x", "/data/../etc", "/data/./x", "/a\0b"] {
        assert!(bad.parse::<TransferPath>().is_err(), "{bad:?} parsed");
    }
    let name: FileName = "dump.sql".parse().unwrap();
    assert_eq!(path("/").join(&name).as_ref(), "/dump.sql");
    assert_eq!(path("/data").join(&name).as_ref(), "/data/dump.sql");
}

#[test]
fn file_names_are_one_segment() {
    assert!("dump.sql".parse::<FileName>().is_ok());
    assert!(".hidden".parse::<FileName>().is_ok());
    assert!("x".repeat(255).parse::<FileName>().is_ok());
    for bad in ["", ".", "..", "a/b", "/a", "a\0", &"x".repeat(256)] {
        assert!(bad.parse::<FileName>().is_err(), "{bad:?} parsed");
    }
}

#[test]
fn the_deepest_volume_holding_a_path_is_named() {
    let volume = |name: &str, target: &str| MountedVolume {
        name: name.to_owned(),
        target: target.to_owned(),
    };
    let volumes = [
        volume("hoster-app-data", "/data"),
        volume("hoster-app-db", "/data/db"),
        volume("hoster-app-cache", "/cache/"),
    ];
    let at = |p: &str| path(p).volume_in(volumes.clone()).map(|v| v.name);
    assert_eq!(at("/data").as_deref(), Some("hoster-app-data"));
    assert_eq!(at("/data/dump.sql").as_deref(), Some("hoster-app-data"));
    assert_eq!(at("/data/db/base").as_deref(), Some("hoster-app-db"));
    assert_eq!(at("/cache/x").as_deref(), Some("hoster-app-cache"));
    // A sibling with the same prefix is not inside.
    assert_eq!(at("/database"), None);
    assert_eq!(at("/tmp/x"), None);
    assert_eq!(at("/"), None);
}

/// One regular file, delivered in every chunking from one byte to all at once: its name, size
/// and content, and nothing else.
#[tokio::test]
async fn one_regular_file_is_read_whatever_the_chunks() {
    let content: Vec<u8> = (0..1500u32).map(|i| (i % 253) as u8).collect();
    let bytes = archive(&[("dump.sql", tar::EntryType::Regular, &content)]);
    for chunk in [1, 7, 100, 511, 512, 513, 4096, bytes.len()] {
        let download = open(bytes.clone(), chunk).await.unwrap();
        assert_eq!(download.name, "dump.sql");
        assert_eq!(download.size, 1500);
        assert_eq!(
            read_all(download.body).await.unwrap(),
            content,
            "chunks of {chunk}"
        );
    }
}

/// Empty files and files of exactly one block have no padding.
#[tokio::test]
async fn files_without_padding_are_read() {
    for len in [0usize, 512, 1024] {
        let content = vec![7u8; len];
        let bytes = archive(&[("f", tar::EntryType::Regular, &content)]);
        let download = open(bytes, 300).await.unwrap();
        assert_eq!(download.size, len as u64);
        assert_eq!(read_all(download.body).await.unwrap(), content);
    }
}

/// Long names come as a GNU long-name entry (`tar`) or a PAX `path` record (podman, Go's
/// `archive/tar`); the PAX `size` record wins over the header's.
#[tokio::test]
async fn long_names_and_pax_records_are_read() {
    let long = "n".repeat(150);
    let bytes = archive(&[(&long, tar::EntryType::Regular, b"hello")]);
    let download = open(bytes, 64).await.unwrap();
    assert_eq!(download.name, long);
    assert_eq!(read_all(download.body).await.unwrap(), b"hello");

    // As Go's `archive/tar` writes a name over 100 bytes, with a `size` record too.
    let record = |key: &str, value: &str| {
        let body = format!(" {key}={value}\n");
        let mut len = body.len() + 1;
        while format!("{len}").len() + body.len() != len {
            len += 1;
        }
        format!("{len}{body}")
    };
    let extensions = record("path", &long) + &record("size", "5");
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::XHeader);
    header.set_size(extensions.len() as u64);
    builder
        .append_data(&mut header, "PaxHeaders.0/x", extensions.as_bytes())
        .unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    // The header's size field says 0; the PAX record says 5, and 5 bytes follow.
    header.set_size(0);
    builder
        .append_data(&mut header, "short", &b"world"[..])
        .unwrap();
    let bytes = builder.into_inner().unwrap();
    let download = open(bytes, 100).await.unwrap();
    assert_eq!(download.name, long);
    assert_eq!(download.size, 5);
    assert_eq!(read_all(download.body).await.unwrap(), b"world");
}

/// A directory's archive starts with the directory: refused before any content. So is any other
/// entry type.
#[tokio::test]
async fn directories_and_other_types_are_refused() {
    let bytes = archive(&[
        ("d/", tar::EntryType::Directory, b""),
        ("d/a", tar::EntryType::Regular, b"a"),
    ]);
    assert_eq!(
        open(bytes, 512).await.unwrap_err(),
        RuntimeError::Transfer(TransferRefusal::Directory {
            path: "/data/x".into()
        })
    );
    for kind in [
        tar::EntryType::Symlink,
        tar::EntryType::Char,
        tar::EntryType::Fifo,
    ] {
        let bytes = archive(&[("x", kind, b"")]);
        assert_eq!(
            open(bytes, 512).await.unwrap_err(),
            RuntimeError::Transfer(TransferRefusal::NotRegular {
                path: "/data/x".into()
            }),
            "{kind:?}"
        );
    }
}

/// What is not one well-formed regular file is a runtime error naming the path, not a refusal:
/// an empty stream, an archive without entries, a corrupt header, a file cut short, and a
/// second entry after the file (found once the file was read).
#[tokio::test]
async fn malformed_archives_fail() {
    let malformed = |err: RuntimeError| match err {
        RuntimeError::Api {
            operation: Operation::Transfer,
            message,
        } => {
            assert!(message.contains("`/data/x`"), "{message}");
            message
        }
        other => panic!("not a malformed archive: {other:?}"),
    };
    assert!(malformed(open(Vec::new(), 1).await.unwrap_err()).contains("empty"));
    assert!(malformed(open(vec![0; 1024], 512).await.unwrap_err()).contains("no file"));

    let mut corrupt = archive(&[("f", tar::EntryType::Regular, b"abc")]);
    corrupt[0] = b'g';
    assert!(malformed(open(corrupt, 512).await.unwrap_err()).contains("corrupt"));

    let content = vec![1u8; 2000];
    let mut cut = archive(&[("f", tar::EntryType::Regular, &content)]);
    cut.truncate(512 + 1000);
    let download = open(cut, 256).await.unwrap();
    assert!(malformed(read_all(download.body).await.unwrap_err()).contains("ends before"));

    let two = archive(&[
        ("f", tar::EntryType::Regular, b"abc"),
        ("g", tar::EntryType::Regular, b"def"),
    ]);
    let download = open(two, 512).await.unwrap();
    assert!(malformed(read_all(download.body).await.unwrap_err()).contains("more than one"));
}

/// An error from podman's stream ends the body with that error.
#[tokio::test]
async fn a_failing_stream_fails_the_body() {
    let bytes = archive(&[("f", tar::EntryType::Regular, &[5u8; 4000])]);
    let lost = RuntimeError::Api {
        operation: Operation::Transfer,
        message: "lost".into(),
    };
    let chunks = vec![
        Ok(Bytes::copy_from_slice(&bytes[..1024])),
        Err(lost.clone()),
    ];
    let download = TarReader::open(stream::iter(chunks).boxed(), path("/data/x"))
        .await
        .unwrap();
    assert_eq!(read_all(download.body).await.unwrap_err(), lost);
}

async fn upload_bytes(name: &str, size: u64, content: Vec<Vec<u8>>) -> io::Result<Vec<u8>> {
    let archive = UploadArchive::new(&name.parse().unwrap(), size, 1_700_000_000).unwrap();
    let chunks = content.into_iter().map(|c| Ok(Bytes::from(c)));
    let mut stream = Box::pin(archive.stream(stream::iter(chunks)));
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

/// The upload is one regular file, mode 0644, owner 0:0, with the content as streamed, padded
/// to a block and followed by the end of the archive; `tar` reads it back. A long name gets a
/// GNU long-name entry.
#[tokio::test]
async fn uploads_are_one_entry_archives() {
    for name in ["dump.sql", &"n".repeat(200)] {
        let content: Vec<u8> = (0..3000u32).map(|i| (i % 7) as u8).collect();
        let parts = vec![content[..1000].to_vec(), content[1000..].to_vec()];
        let bytes = upload_bytes(name, 3000, parts).await.unwrap();
        assert_eq!(bytes.len() % 512, 0);
        assert!(bytes.ends_with(&[0; 1024]));
        let mut archive = tar::Archive::new(&bytes[..]);
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        let header = entry.header();
        assert_eq!(header.entry_type(), tar::EntryType::Regular);
        assert_eq!(header.mode().unwrap(), 0o644);
        assert_eq!((header.uid().unwrap(), header.gid().unwrap()), (0, 0));
        assert_eq!(header.mtime().unwrap(), 1_700_000_000);
        assert_eq!(entry.path().unwrap().to_str().unwrap(), name);
        let mut read = Vec::new();
        entry.read_to_end(&mut read).unwrap();
        assert_eq!(read, content);
        assert!(entries.next().is_none());
    }
    // An empty file, and one of exactly a block: no padding.
    assert_eq!(
        upload_bytes("e", 0, vec![]).await.unwrap().len(),
        512 + 1024
    );
    assert_eq!(
        upload_bytes("b", 512, vec![vec![1; 512]])
            .await
            .unwrap()
            .len(),
        512 + 512 + 1024
    );
}

/// Content that is shorter or longer than the size the header promised ends the stream with
/// an error, never with a well-formed archive.
#[tokio::test]
async fn uploads_of_a_changing_file_fail() {
    let short = upload_bytes("f", 100, vec![vec![1; 99]]).await.unwrap_err();
    assert_eq!(short.kind(), io::ErrorKind::UnexpectedEof);
    let long = upload_bytes("f", 100, vec![vec![1; 60], vec![1; 60]])
        .await
        .unwrap_err();
    assert_eq!(long.kind(), io::ErrorKind::InvalidData);
}

/// The reader's own output feeds back through the download reader.
#[tokio::test]
async fn an_upload_archive_reads_back_as_a_download() {
    let content: Vec<u8> = (0..70_000u32).map(|i| (i % 11) as u8).collect();
    let bytes = upload_bytes("back.bin", content.len() as u64, vec![content.clone()])
        .await
        .unwrap();
    let download = open(bytes, 1000).await.unwrap();
    assert_eq!(download.name, "back.bin");
    assert_eq!(read_all(download.body).await.unwrap(), content);
}
