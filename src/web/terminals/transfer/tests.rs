//! File transfer against the fake runtime: the download's headers, streaming and event, the
//! upload's spool and its cleanup on success, failure and at startup, the cap, overwrite,
//! the one-at-a-time limit, the pages, and the CSRF and origin refusals.

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, Response, header};
use http_body_util::BodyExt as _;

use super::*;
use crate::runtime::fake::FakeFile;
use crate::runtime::{ContainerRuntime, ContainerSpec, Operation, VolumeMount};
use crate::store::{DeploymentId, EventKind};
use crate::web::auth::tests::ORIGIN;
use crate::web::terminals::tests::{Harness, start};

const DOWNLOAD: &str = "/stacks/notes/services/api/files/download";
const UPLOAD: &str = "/stacks/notes/services/api/files/upload";
const BOUNDARY: &str = "XhosterTransferX";

impl Harness {
    /// A download as a link or the form on the page asks for it.
    async fn download(&self, query: &str) -> Response<Body> {
        self.download_from(query, Some("same-origin")).await
    }

    async fn download_from(&self, query: &str, fetch_site: Option<&str>) -> Response<Body> {
        let mut request = Request::get(format!("{DOWNLOAD}?{query}"))
            .header(header::COOKIE, &self.browser.cookie);
        if let Some(site) = fetch_site {
            request = request.header("sec-fetch-site", site);
        }
        self.app.send(request.body(Body::empty()).unwrap()).await
    }

    /// An upload as the form sends it without JavaScript: the CSRF token as the first field,
    /// no header.
    async fn upload(&self, fields: &[(&str, &str)], file: Option<(&str, &[u8])>) -> Response<Body> {
        let csrf = self.browser.csrf.clone();
        let mut all = vec![("csrf", csrf.as_str())];
        all.extend_from_slice(fields);
        self.upload_raw(&all, file, None).await
    }

    async fn upload_raw(
        &self,
        fields: &[(&str, &str)],
        file: Option<(&str, &[u8])>,
        origin: Option<&str>,
    ) -> Response<Body> {
        let request = Request::post(UPLOAD)
            .header(header::COOKIE, &self.browser.cookie)
            .header(header::ORIGIN, origin.unwrap_or(ORIGIN))
            .header("sec-fetch-site", "same-origin")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(multipart(fields, file)))
            .unwrap();
        self.app.send(request).await
    }

    /// The `file_downloaded` events, once the dropped body's task has written them: waits a
    /// little for `count` of them, then answers what is there.
    async fn downloaded(&self, count: usize) -> Vec<crate::store::Event> {
        for _ in 0..50 {
            let events = self.events_of(EventKind::FileDownloaded);
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.events_of(EventKind::FileDownloaded)
    }

    /// What is left in the upload spool.
    fn spooled(&self) -> Vec<std::path::PathBuf> {
        match std::fs::read_dir(self.terminals().transfers.spool().dir()) {
            Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// A multipart body with `fields` and then `file` (its name and content) as `file`.
fn multipart(fields: &[(&str, &str)], file: Option<(&str, &[u8])>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    if let Some((name, content)) = file {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn text(response: Response<Body>) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn header_of(response: &Response<Body>, name: header::HeaderName) -> &str {
    response.headers().get(name).unwrap().to_str().unwrap()
}

#[tokio::test]
async fn a_download_streams_the_file_with_its_name_and_size_and_is_recorded() {
    let h = Harness::new().await;
    let size = 3 * FakeFile::CHUNK as u64 + 17;
    h.app
        .runtime
        .put_file(&h.api, "/data/b3.dump", FakeFile::Generated { size });
    let response = h.download("path=/data/b3.dump").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_of(&response, header::CONTENT_TYPE),
        "application/octet-stream"
    );
    assert_eq!(
        header_of(&response, header::CONTENT_LENGTH),
        size.to_string()
    );
    assert_eq!(
        header_of(&response, header::CONTENT_DISPOSITION),
        "attachment; filename=\"b3.dump\"; filename*=UTF-8''b3.dump"
    );
    assert_eq!(header_of(&response, header::CACHE_CONTROL), "no-store");
    // The strict policy: this is no terminal page.
    assert!(!header_of(&response, header::CONTENT_SECURITY_POLICY).contains("unsafe-inline"));
    assert!(
        h.events_of(EventKind::FileDownloaded).is_empty(),
        "not before the body is sent"
    );
    // Read as hyper does with a Content-Length: up to the last byte, then the body is dropped
    // without being polled for its end.
    let mut body = response.into_body();
    let mut read = 0u64;
    let mut chunks = 0;
    while read < size {
        let chunk = body.frame().await.unwrap().unwrap().into_data().unwrap();
        for (i, byte) in chunk.iter().enumerate() {
            assert_eq!(*byte, FakeFile::generated_byte(read + i as u64));
        }
        read += chunk.len() as u64;
        chunks += 1;
    }
    assert_eq!(read, size);
    assert!(chunks > 1, "streamed in chunks, not buffered");
    drop(body);
    let events = h.downloaded(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].stack.as_deref(), Some("notes"));
    assert!(
        events[0]
            .message
            .starts_with("@octocat downloaded /data/b3.dump (192.0 KiB) from api (g2)"),
        "{}",
        events[0].message
    );

    // An empty file has no bytes to wait for.
    h.app
        .runtime
        .put_file(&h.api, "/data/empty", FakeFile::Content(Bytes::new()));
    let response = h.download("path=/data/empty").await;
    assert_eq!(header_of(&response, header::CONTENT_LENGTH), "0");
    drop(response);
    assert_eq!(h.downloaded(2).await.len(), 2);
}

#[tokio::test]
async fn a_download_that_fails_or_is_abandoned_midway_is_not_recorded() {
    let h = Harness::new().await;
    let size = 4 * FakeFile::CHUNK as u64;
    h.app.runtime.put_file(
        &h.api,
        "/data/broken",
        FakeFile::Broken {
            size,
            after: FakeFile::CHUNK as u64,
        },
    );
    let response = h.download("path=/data/broken").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.into_body().collect().await.is_err());
    assert!(h.downloaded(1).await.is_empty());

    h.app
        .runtime
        .put_file(&h.api, "/data/big", FakeFile::Generated { size });
    let mut body = h.download("path=/data/big").await.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);
    assert!(h.downloaded(1).await.is_empty());
    // The abandoned download gave its slot back.
    let again = h.download("path=/data/big").await;
    assert_eq!(again.status(), StatusCode::OK);
}

#[tokio::test]
async fn one_download_and_one_upload_run_at_a_time() {
    let h = Harness::new().await;
    let size = 4 * FakeFile::CHUNK as u64;
    h.app
        .runtime
        .put_file(&h.api, "/data/big", FakeFile::Generated { size });
    let first = h.download("path=/data/big").await;
    assert_eq!(first.status(), StatusCode::OK);
    let second = h.download("path=/data/big").await;
    assert_eq!(second.status(), StatusCode::CONFLICT);
    assert!(text(second).await.contains("Another download is running"));
    // An upload is the other direction and is not held up.
    let upload = h
        .upload(&[("dir", "/tmp")], Some(("a.txt", b"hello")))
        .await;
    assert_eq!(upload.status(), StatusCode::OK, "{}", text(upload).await);
    drop(first);
    assert_eq!(h.download("path=/data/big").await.status(), StatusCode::OK);

    let held = h.terminals().transfers.start(Direction::Upload).unwrap();
    let refused = h
        .upload(&[("dir", "/tmp")], Some(("b.txt", b"hello")))
        .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(text(refused).await.contains("Another upload is running"));
    assert!(h.spooled().is_empty(), "refused before spooling");
    drop(held);
}

#[tokio::test]
async fn download_refusals_are_the_page_with_the_reason() {
    let h = Harness::new().await;
    h.app
        .runtime
        .put_file(&h.api, "/data/dir/file", FakeFile::Content("x".into()));
    h.app
        .runtime
        .put_file(&h.api, "/dev/null", FakeFile::Special);
    for (query, status, says) in [
        (
            "path=/data/dir",
            StatusCode::UNPROCESSABLE_ENTITY,
            "make an archive of it in the terminal first",
        ),
        (
            "path=/data/none",
            StatusCode::NOT_FOUND,
            "There is no file at `/data/none`.",
        ),
        (
            "path=/dev/null",
            StatusCode::UNPROCESSABLE_ENTITY,
            "is not a regular file",
        ),
        (
            "path=data",
            StatusCode::UNPROCESSABLE_ENTITY,
            "is not an absolute path",
        ),
        (
            "path=/data/dir/file&generation=7",
            StatusCode::CONFLICT,
            "g7 of api is not running.",
        ),
        (
            "path=/data/dir/file&generation=x",
            StatusCode::UNPROCESSABLE_ENTITY,
            "is not a generation",
        ),
    ] {
        let response = h.download(query).await;
        assert_eq!(response.status(), status, "{query}");
        assert!(
            header_of(&response, header::CONTENT_TYPE).starts_with("text/html"),
            "{query}"
        );
        let html = text(response).await;
        assert!(html.contains(says), "{query}: {html}");
        assert!(
            html.contains("<section class=\"card transfer\""),
            "{query}: the form again"
        );
    }
    // The path asked for is filled in again.
    let html = text(h.download("path=/data/none").await).await;
    assert!(html.contains(r#"name="path" value="/data/none""#), "{html}");

    let unknown = h
        .app
        .send(
            Request::get("/stacks/notes/services/nope/files/download?path=/a")
                .header(header::COOKIE, &h.browser.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    let stopped = h.download("path=/data/dir/file").await;
    assert_eq!(stopped.status(), StatusCode::CONFLICT);
    assert!(text(stopped).await.contains("api is not running."));
    assert!(h.events_of(EventKind::FileDownloaded).is_empty());
}

#[tokio::test]
async fn a_download_needs_a_same_origin_fetch_when_the_browser_says() {
    let h = Harness::new().await;
    h.app
        .runtime
        .put_file(&h.api, "/a", FakeFile::Content("x".into()));
    for site in ["cross-site", "same-site", "none"] {
        let response = h.download_from("path=/a", Some(site)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{site}");
    }
    // A client that sends no Sec-Fetch-Site (curl) is not a browser being misled.
    let response = h.download_from("path=/a", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    text(response).await;
    // A foreign Origin is refused too.
    let foreign = h
        .app
        .send(
            Request::get(format!("{DOWNLOAD}?path=/a"))
                .header(header::COOKIE, &h.browser.cookie)
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    // Without a session it is a login, as every admin page.
    let anonymous = h
        .app
        .send(
            Request::get(format!("{DOWNLOAD}?path=/a"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(anonymous.status(), StatusCode::SEE_OTHER);
    assert_eq!(h.downloaded(1).await.len(), 1);
}

#[tokio::test]
async fn an_upload_is_spooled_sent_recorded_and_its_spool_deleted() {
    let h = Harness::new().await;
    let response = h
        .upload(
            &[("dir", "/tmp/in"), ("generation", "g2")],
            Some(("notes.txt", b"hello")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!header_of(&response, header::CONTENT_SECURITY_POLICY).contains("unsafe-inline"));
    let html = text(response).await;
    assert!(
        html.contains("Uploaded /tmp/in/notes.txt (5 B) to g2 ("),
        "{html}"
    );
    assert!(
        html.contains("in the container&#x27;s own layer, which a redeploy discards")
            || html.contains("in the container's own layer, which a redeploy discards"),
        "{html}"
    );
    assert_eq!(
        h.app.runtime.file(&h.api, "/tmp/in/notes.txt"),
        Some(FakeFile::Content("hello".into()))
    );
    assert!(h.spooled().is_empty(), "{:?}", h.spooled());
    let events = h.events_of(EventKind::FileUploaded);
    assert_eq!(events.len(), 1);
    assert!(
        events[0]
            .message
            .starts_with("@octocat uploaded /tmp/in/notes.txt (5 B) to api (g2)"),
        "{}",
        events[0].message
    );
    // Nothing of the content reaches the event.
    assert!(!format!("{:?}", events[0]).contains("hello"));
}

#[tokio::test]
async fn an_upload_into_a_volume_says_so() {
    let h = Harness::new().await;
    let generation = ServiceGeneration {
        stack: "notes".parse().unwrap(),
        service: "api".parse().unwrap(),
        generation: 3,
    };
    let image = format!("ghcr.io/acme/notes-api@sha256:{}", "ab".repeat(32));
    let mut spec = ContainerSpec::new(&generation, DeploymentId::from(1), image.parse().unwrap());
    let data = VolumeMount::named(&"notes".parse().unwrap(), "data", "/data").unwrap();
    h.app.runtime.ensure_volume(data.spec()).await.unwrap();
    spec.volumes = vec![data];
    let id = h.app.runtime.create_container(&spec).await.unwrap();
    h.app.runtime.start(&id).await.unwrap();
    let response = h
        .upload(
            &[("dir", "/data"), ("generation", "3")],
            Some(("a.sql", b"select 1;")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    assert!(
        html.contains(
            "It is in the volume hoster-notes-data (mounted at /data), which a redeploy keeps."
        ),
        "{html}"
    );
    assert!(h.app.runtime.file(&id, "/data/a.sql").is_some());
    assert!(h.app.runtime.file(&h.api, "/data/a.sql").is_none());
}

#[tokio::test]
async fn an_upload_replaces_a_file_only_when_ticked() {
    let h = Harness::new().await;
    h.app
        .runtime
        .put_file(&h.api, "/tmp/a.txt", FakeFile::Content("old".into()));
    let refused = h.upload(&[("dir", "/tmp")], Some(("a.txt", b"new"))).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let html = text(refused).await;
    assert!(html.contains("`/tmp/a.txt` already exists"), "{html}");
    assert!(html.contains(r#"name="dir" value="/tmp""#), "{html}");
    assert_eq!(
        h.app.runtime.file(&h.api, "/tmp/a.txt"),
        Some(FakeFile::Content("old".into()))
    );
    // Refused before the file was received: nothing was spooled (the spool directory is made
    // by the first spooled upload) and nothing reached the upload.
    assert!(!h.terminals().transfers.spool().dir().exists());
    assert!(h.app.runtime.uploads().is_empty());
    assert!(h.events_of(EventKind::FileUploaded).is_empty());

    // A directory that is a file is refused the same way.
    let into_file = h
        .upload(&[("dir", "/tmp/a.txt")], Some(("b.txt", b"new")))
        .await;
    assert_eq!(into_file.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        text(into_file)
            .await
            .contains("`/tmp/a.txt` is not a directory")
    );
    assert!(!h.terminals().transfers.spool().dir().exists());
    assert!(h.app.runtime.uploads().is_empty());

    let replaced = h
        .upload(
            &[("dir", "/tmp"), ("overwrite", "on")],
            Some(("a.txt", b"new")),
        )
        .await;
    assert_eq!(replaced.status(), StatusCode::OK);
    assert!(
        text(replaced)
            .await
            .contains("replacing the file that was there")
    );
    assert_eq!(
        h.app.runtime.file(&h.api, "/tmp/a.txt"),
        Some(FakeFile::Content("new".into()))
    );
    assert!(h.spooled().is_empty());
}

#[tokio::test]
async fn a_failed_upload_deletes_its_spool_and_records_nothing() {
    let h = Harness::new().await;
    h.app.runtime.fail_next(
        Operation::Transfer,
        RuntimeError::Api {
            operation: Operation::Transfer,
            message: "lost".into(),
        },
    );
    let response = h.upload(&[("dir", "/tmp")], Some(("a.txt", b"abc"))).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(h.spooled().is_empty());
    assert!(h.events_of(EventKind::FileUploaded).is_empty());

    for (fields, file, status) in [
        (
            vec![("dir", "tmp")],
            Some(("a.txt", &b"x"[..])),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            vec![("dir", "/tmp")],
            Some(("", &b""[..])),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            vec![("dir", "/tmp")],
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            vec![("dir", "/tmp"), ("generation", "9")],
            Some(("a.txt", &b"x"[..])),
            StatusCode::CONFLICT,
        ),
    ] {
        let response = h.upload(&fields, file).await;
        assert_eq!(response.status(), status, "{fields:?}");
        assert!(h.spooled().is_empty());
    }
    assert!(h.events_of(EventKind::FileUploaded).is_empty());
}

#[tokio::test]
async fn an_upload_over_the_cap_is_refused_and_its_spool_deleted() {
    let mut h = Harness::new().await;
    h.app.app.terminals = h.app.app.terminals.clone().with_upload_cap(1000);
    let response = h
        .upload(&[("dir", "/tmp")], Some(("big.bin", &[7u8; 1001])))
        .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(text(response).await.contains("larger than"));
    assert!(h.spooled().is_empty());
    assert!(h.app.runtime.uploads().is_empty(), "nothing reached podman");
    let at_cap = h
        .upload(&[("dir", "/tmp")], Some(("ok.bin", &[7u8; 1000])))
        .await;
    assert_eq!(at_cap.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_upload_route_takes_more_than_the_default_body_limit() {
    let h = Harness::new().await;
    let content = vec![1u8; 3 << 20];
    let response = h
        .upload(&[("dir", "/tmp")], Some(("big.bin", &content)))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        text(response).await
    );
    assert_eq!(h.app.runtime.uploads()[0].size, 3 << 20);
}

#[tokio::test]
async fn an_upload_needs_the_csrf_token_and_the_admin_origin() {
    let h = Harness::new().await;
    let file = Some(("a.txt", &b"x"[..]));
    // A valid token sent only after the file: the file field is reached before any token, so
    // the upload is refused there, before a byte of it is spooled. The spool directory is made
    // by the first spooled upload, so it does not even exist yet.
    let mut late = multipart(&[("dir", "/tmp")], file);
    late.truncate(late.len() - format!("--{BOUNDARY}--\r\n").len());
    late.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{}\r\n\
             --{BOUNDARY}--\r\n",
            h.browser.csrf
        )
        .as_bytes(),
    );
    let request = Request::post(UPLOAD)
        .header(header::COOKIE, &h.browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header("sec-fetch-site", "same-origin")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(late))
        .unwrap();
    let after_file = h.app.send(request).await;
    assert_eq!(after_file.status(), StatusCode::FORBIDDEN);
    assert!(
        !h.terminals().transfers.spool().dir().exists(),
        "nothing was spooled"
    );
    assert!(h.app.runtime.uploads().is_empty());

    // No token at all, and a wrong one.
    let none = h.upload_raw(&[("dir", "/tmp")], file, None).await;
    assert_eq!(none.status(), StatusCode::FORBIDDEN);
    let wrong = h
        .upload_raw(&[("csrf", "nope"), ("dir", "/tmp")], file, None)
        .await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    let foreign = h
        .upload_raw(
            &[("csrf", &h.browser.csrf), ("dir", "/tmp")],
            file,
            Some("https://evil.example"),
        )
        .await;
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    // A valid token in the body never stands in for the origin check: a sibling subdomain
    // (`same-site`, whose request carries the `SameSite=Lax` cookie, ADR-0076 §3), and a
    // request that says where it comes from neither way, are refused as well.
    for fetch_site in [Some("same-site"), None] {
        let mut request = Request::post(UPLOAD).header(header::COOKIE, &h.browser.cookie);
        if let Some(site) = fetch_site {
            request = request.header("sec-fetch-site", site);
        }
        let request = request
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(multipart(
                &[("csrf", &h.browser.csrf), ("dir", "/tmp")],
                file,
            )))
            .unwrap();
        assert_eq!(
            h.app.send(request).await.status(),
            StatusCode::FORBIDDEN,
            "{fetch_site:?}"
        );
    }
    assert!(h.app.runtime.uploads().is_empty());
    assert!(h.spooled().is_empty());

    // The header works as on every other POST.
    let request = Request::post(UPLOAD)
        .header(header::COOKIE, &h.browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header("x-csrf-token", &h.browser.csrf)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(multipart(&[("dir", "/tmp")], file)))
        .unwrap();
    assert_eq!(h.app.send(request).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_files_page_offers_both_forms_under_the_strict_policy() {
    let h = Harness::new().await;
    start(&h.app, "api", 3).await;
    let response = h
        .app
        .get(
            "/stacks/notes/services/api/files?generation=3",
            Some(&h.browser.cookie),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!header_of(&response, header::CONTENT_SECURITY_POLICY).contains("unsafe-inline"));
    let html = text(response).await;
    assert!(html.contains(&format!(r#"action="{DOWNLOAD}""#)), "{html}");
    assert!(
        html.contains(&format!(
            r#"method="post" enctype="multipart/form-data" action="{UPLOAD}""#
        )),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<input type="hidden" name="csrf" value="{}">"#,
            h.browser.csrf
        )),
        "{html}"
    );
    assert!(html.contains(r#"<option value="3" selected>"#), "{html}");
    assert!(!html.contains("target=\"_blank\""), "{html}");
    assert!(
        !html.contains("<script type=\"module\""),
        "no script of its own"
    );
    // The upload's file comes after every other field, so they are checked before it is read.
    let upload = &html[html.find(UPLOAD).unwrap()..];
    let file = upload.find(r#"name="file""#).unwrap();
    for field in [
        r#"name="csrf""#,
        r#"name="generation""#,
        r#"name="dir""#,
        r#"name="overwrite""#,
    ] {
        assert!(upload.find(field).unwrap() < file, "{field}");
    }

    // Beside the terminal, the forms answer in a new tab so the terminal stays.
    let terminal = text(
        h.app
            .get(
                "/stacks/notes/services/api/terminal",
                Some(&h.browser.cookie),
            )
            .await,
    )
    .await;
    assert!(
        terminal.contains("<section class=\"card transfer\""),
        "{terminal}"
    );
    assert_eq!(
        terminal.matches("target=\"_blank\"").count(),
        2,
        "{terminal}"
    );

    let unknown = h
        .app
        .get("/stacks/notes/services/nope/files", Some(&h.browser.cookie))
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_service_that_does_not_run_gets_no_forms() {
    let h = Harness::new().await;
    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    let html = text(
        h.app
            .get("/stacks/notes/services/api/files", Some(&h.browser.cookie))
            .await,
    )
    .await;
    assert!(html.contains("api is not running."), "{html}");
    assert!(
        !html.contains("<form class=\"card-body transfer-form\""),
        "{html}"
    );
}

#[test]
fn an_attachment_names_the_file_in_ascii_and_in_full() {
    assert_eq!(
        Attachment("b3.dump").to_string(),
        "attachment; filename=\"b3.dump\"; filename*=UTF-8''b3.dump"
    );
    assert_eq!(
        Attachment("rapport \"ö\"\\.txt").to_string(),
        "attachment; filename=\"rapport ____.txt\"; \
         filename*=UTF-8''rapport%20%22%C3%B6%22%5C.txt"
    );
    assert_eq!(
        Attachment("a\r\nb").to_string(),
        "attachment; filename=\"a__b\"; filename*=UTF-8''a%0D%0Ab"
    );
}

#[test]
fn refusals_say_what_to_do() {
    let refusal = |r| TransferError::from(RuntimeError::Transfer(r));
    let directory = refusal(TransferRefusal::Directory {
        path: "/data".into(),
    });
    assert_eq!(directory.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        directory
            .to_string()
            .starts_with("`/data` is a directory: only a single file"),
        "{directory}"
    );
    let exists = refusal(TransferRefusal::Exists {
        path: "/tmp/a".into(),
    });
    assert_eq!(exists.status(), StatusCode::CONFLICT);
    assert!(exists.to_string().contains("Replace an existing file"));
    let missing = refusal(TransferRefusal::Missing {
        path: "/nope".into(),
    });
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(missing.to_string(), "There is no file at `/nope`.");
}

#[test]
fn the_upload_cap_is_4_gib_and_the_route_allows_it() {
    assert_eq!(Terminals::MAX_UPLOAD, 4_294_967_296);
    assert!(Terminals::UPLOAD_BODY_LIMIT as u64 > Terminals::MAX_UPLOAD);
}

#[tokio::test]
async fn the_spool_is_cleared_at_startup() {
    let dir = tempfile::TempDir::new().unwrap();
    let spool = Spool::in_state_dir(dir.path());
    spool.clear().await; // No directory yet: nothing to do.
    let left = spool.create().await.unwrap();
    let path = left.path.clone();
    std::mem::forget(left);
    assert!(path.exists());
    spool.clear().await;
    assert!(!path.exists());
    assert!(dir.path().join(Spool::DIR).is_dir(), "the directory stays");
}

#[tokio::test]
async fn a_spool_file_is_private_and_deleted_when_dropped() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();
    let spool = Spool::in_state_dir(dir.path());
    let mut file = spool.create().await.unwrap();
    file.write(b"abc", 3).await.unwrap();
    assert!(matches!(
        file.write(b"d", 3).await,
        Err(TransferError::TooLarge(3))
    ));
    let mode = |p: &FsPath| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file.path), 0o600);
    assert_eq!(mode(&dir.path().join(Spool::DIR)), 0o700);
    let path = file.path.clone();
    drop(file);
    assert!(!path.exists());
}
