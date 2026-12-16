use super::*;
use axum::body::to_bytes;
use axum::http::Request;
use tower::ServiceExt;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("yawn-image-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    dir
}

fn state(dir: &std::path::Path, extra: &str) -> Arc<State> {
    let project = yawn::config::ProjectConfig::parse(extra).unwrap();
    State::new(Config::new(&project, dir.to_path_buf(), dir.join("assets")).unwrap())
}

async fn get(state: &Arc<State>, uri: &str, accept: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::builder().uri(uri).header("accept", accept).body(Body::empty()).unwrap();
    let response = router_with(state.clone()).oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    (status, headers, to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
}

fn how(h: &HeaderMap) -> &str {
    h.get("x-yawn-image").and_then(|v| v.to_str().ok()).unwrap_or("")
}

#[tokio::test]
async fn a_file_of_assets_is_resized_and_kept() {
    let dir = temp("local");
    std::fs::write(dir.join("assets/hero.png"), codec::sample(1200, 600, false)).unwrap();
    let s = state(&dir, "");
    let url = "/_yawn/image?url=%2Fassets%2Fhero.png&w=640";
    let (status, h, body) = get(&s, url, "image/webp,*/*").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (h["content-type"].to_str().unwrap(), how(&h), h["vary"].to_str().unwrap()),
        ("image/webp", "miss", "Accept")
    );
    let img = image::load_from_memory(&body).unwrap();
    assert_eq!((img.width(), img.height()), (640, 320));
    let (_, h, again) = get(&s, url, "image/webp").await;
    assert_eq!((how(&h), again), ("hit", body.clone()));
    let (status, _, empty) = get(&s, url, "image/webp").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!empty.is_empty());
    let request = Request::builder()
        .uri(url)
        .header("accept", "image/webp")
        .header("if-none-match", h["etag"].to_str().unwrap())
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_with(s.clone()).oneshot(request).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
    let (_, h, plain) = get(&s, url, "image/png").await;
    assert_eq!(h["content-type"], "image/jpeg");
    assert_ne!(plain, body);
    assert_eq!(s.store.len(), 2);
    let restarted = state(&dir, "");
    assert_eq!(restarted.store.len(), 2);
    let (_, h, _) = get(&restarted, url, "image/webp").await;
    assert_eq!(how(&h), "hit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_changed_file_is_made_again_at_once() {
    let dir = temp("changed");
    std::fs::write(dir.join("assets/a.png"), codec::sample(800, 400, false)).unwrap();
    let s = state(&dir, "");
    let url = "/_yawn/image?url=%2Fassets%2Fa.png&w=320";
    let (_, _, first) = get(&s, url, "image/webp").await;
    std::fs::write(dir.join("assets/a.png"), codec::sample(800, 800, false)).unwrap();
    let (_, h, second) = get(&s, url, "image/webp").await;
    assert_eq!(how(&h), "miss");
    assert_ne!(first, second);
    assert_eq!(image::load_from_memory(&second).unwrap().height(), 320);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn what_is_not_allowed_is_refused() {
    let dir = temp("refused");
    std::fs::write(dir.join("assets/a.png"), codec::sample(100, 100, false)).unwrap();
    let s = state(&dir, "[images]\nremote=[\"https://cms.example/**\"]");
    for (uri, why) in [
        ("/_yawn/image?url=%2Fassets%2Fa.png&w=333", "width"),
        ("/_yawn/image?url=%2Fassets%2Fa.png&w=320&q=10", "quality"),
        ("/_yawn/image?url=https%3A%2F%2Fevil.example%2Fa.png&w=320", "pattern"),
        ("/_yawn/image?url=%2Fetc%2Fpasswd&w=320", "path"),
        ("/_yawn/image?url=%2Fassets%2F..%2Fsecret.png&w=320", "dots"),
    ] {
        let (status, _, _) = get(&s, uri, "image/webp").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}");
    }
    let (status, _, _) = get(&s, "/_yawn/image?url=%2Fassets%2Fnone.png&w=320", "image/webp").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn requests_for_one_variant_wait_for_one_run() {
    let dir = temp("flight");
    std::fs::write(dir.join("assets/a.png"), codec::sample(1600, 1200, false)).unwrap();
    let s = state(&dir, "");
    let url = "/_yawn/image?url=%2Fassets%2Fa.png&w=960";
    let all = futures_join(&s, url).await;
    assert!(all.iter().all(|b| *b == all[0]));
    assert_eq!(s.store.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn futures_join(s: &Arc<State>, url: &str) -> Vec<Vec<u8>> {
    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let (s, url) = (s.clone(), url.to_string());
            tokio::spawn(async move { get(&s, &url, "image/webp").await.2 })
        })
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.unwrap());
    }
    out
}

#[tokio::test]
async fn a_stale_image_is_sent_while_a_new_one_is_made() {
    let dir = temp("stale");
    std::fs::write(dir.join("assets/a.png"), codec::sample(500, 500, false)).unwrap();
    let s = state(&dir, "[images]\nmin_ttl=\"1h\"");
    let url = "/_yawn/image?url=%2Fassets%2Fa.png&w=320";
    get(&s, url, "image/webp").await;
    let key = s.store.len();
    assert_eq!(key, 1);
    let name = std::fs::read_dir(&s.config.cache_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "json"))
        .unwrap()
        .path();
    let k = name.file_stem().unwrap().to_string_lossy().into_owned();
    s.store.update(&k, |m| m.created -= 7200);
    let (_, h, _) = get(&s, url, "image/webp").await;
    assert_eq!(how(&h), "stale");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(s.store.meta(&k).unwrap().is_fresh());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_image_from_another_server_follows_its_tag() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let png = codec::sample(900, 450, false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (png, counted) = (png.clone(), counted.clone());
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nCache-Control: max-age=60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    png.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&png).await;
            });
        }
    });
    let dir = temp("remote");
    let source = format!("http://127.0.0.1:{port}/p/a.png");
    let s = state(&dir, &format!("[images]\nremote=[\"http://127.0.0.1:{port}/**\"]"));
    let uri = format!(
        "/_yawn/image?url={}&w=320&tag=post-9",
        source.replace(':', "%3A").replace('/', "%2F")
    );
    let (status, h, body) = get(&s, &uri, "image/webp").await;
    assert_eq!((status, how(&h)), (StatusCode::OK, "miss"));
    assert_eq!(image::load_from_memory(&body).unwrap().width(), 320);
    let (_, h, _) = get(&s, &uri, "image/webp").await;
    assert_eq!(how(&h), "hit");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    s.store.on_tag("post-9", false);
    let (_, h, _) = get(&s, &uri, "image/webp").await;
    assert_eq!(how(&h), "stale");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_, h, _) = get(&s, &uri, "image/webp").await;
    assert_eq!(how(&h), "hit");
    s.store.on_tag("post-9", true);
    assert_eq!(s.store.len(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
