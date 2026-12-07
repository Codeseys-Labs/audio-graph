use super::transfer::{Manifest, Pin, Workspace, install, manifest};
use super::*;
use std::collections::BTreeMap;
use tokio::io::AsyncReadExt;

fn pin(bytes: &[u8]) -> Pin {
    Pin {
        bytes: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
    }
}

struct Store(PathBuf);
impl Store {
    fn new() -> Self {
        let root =
            crate::storage_roots::test_root::process_root().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap()
    }
}

fn bare(url: &str) -> ModelDef<'_> {
    ModelDef {
        name: "Fixture",
        filename: "fixture",
        url,
        expected_size: None,
        description: "",
        component_required_files: None,
        archive_required_files: None,
    }
}

struct Reply {
    range: Option<u64>,
    headers: &'static str,
    body: Vec<u8>,
}

async fn serve(replies: Vec<Reply>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for reply in replies {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
                assert!(head.len() < 4096);
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            let range = head.lines().find_map(|line| line.strip_prefix("range: "));
            assert_eq!(range, reply.range.map(|n| format!("bytes={n}-")).as_deref());
            stream
                .write_all(
                    format!("HTTP/1.1 {}\r\nConnection: close\r\n\r\n", reply.headers).as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(&reply.body).await.unwrap();
        }
    });
    (format!("http://{addr}"), server)
}

const FULL: &str = "200 OK\r\nContent-Length: 11";
const SUFFIX: &str = "206 Partial Content\r\nContent-Range: bytes 5-10/11\r\nContent-Length: 6";
const DATA: &[u8] = b"model-bytes";

fn reply(range: Option<u64>, headers: &'static str, body: &[u8]) -> Reply {
    Reply {
        range,
        headers,
        body: body.to_vec(),
    }
}

#[tokio::test]
async fn interrupted_transfers_resume_restart_and_verify_before_replacement() {
    let cases = [
        vec![reply(Some(5), SUFFIX, b"-bytes")],
        vec![reply(Some(5), FULL, DATA)],
        vec![
            reply(
                Some(5),
                "416 Range Not Satisfiable\r\nContent-Range: bytes */3",
                b"",
            ),
            reply(None, FULL, DATA),
        ],
        vec![reply(Some(5), SUFFIX, b"-wrong"), reply(None, FULL, DATA)],
        vec![
            reply(
                Some(5),
                "206 Partial Content\r\nContent-Range: bytes 5-7/11",
                b"-by",
            ),
            reply(
                Some(8),
                "206 Partial Content\r\nContent-Range: bytes 8-10/11",
                b"tes",
            ),
        ],
    ];
    for next in cases {
        let root = Store::new();
        let target = root.0.join("fixture");
        fs::write(&target, b"prior model").unwrap();
        let mut responses = vec![reply(None, FULL, b"model")];
        responses.extend(next);
        let (url, server) = serve(responses).await;
        let def = bare(&url);
        let pins = Manifest {
            payload: Some(pin(DATA)),
            ..Default::default()
        };
        assert!(install(&def, &pins, &root.0, |_| {}).await.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"prior model");
        install(&def, &pins, &root.0, |_| {}).await.unwrap();
        assert_eq!(fs::read(&target).unwrap(), DATA);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn malformed_range_never_changes_the_prefix_or_published_target() {
    for header in [
        "206 Partial Content",
        "206 Partial Content\r\nContent-Range: bytes 4-10/11",
        "206 Partial Content\r\nContent-Range: bytes 5-9/10",
        "206 Partial Content\r\nContent-Range: bytes 5-11/11",
        "206 Partial Content\r\nContent-Range: bytes 5-10/11\r\nContent-Length: 3",
        "200 OK\r\nContent-Range: bytes 5-10/11",
    ] {
        let root = Store::new();
        let pins = Manifest {
            payload: Some(pin(DATA)),
            ..Default::default()
        };
        let (url, server) = serve(vec![
            reply(None, FULL, b"model"),
            reply(Some(5), header, b""),
            reply(Some(5), SUFFIX, b"-bytes"),
        ])
        .await;
        let def = bare(&url);
        assert!(install(&def, &pins, &root.0, |_| {}).await.is_err());
        assert!(install(&def, &pins, &root.0, |_| {}).await.is_err());
        assert!(!root.0.join(def.filename).exists());
        install(&def, &pins, &root.0, |_| {}).await.unwrap();
        server.await.unwrap();
    }
}

fn archive() -> Vec<u8> {
    let mut tar = tar::Builder::new(bzip2::write::BzEncoder::new(
        Vec::new(),
        bzip2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(DATA.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "upstream/weights.onnx", DATA)
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

#[tokio::test]
async fn archive_checks_compressed_and_expanded_bytes_and_preserves_the_previous_install() {
    let root = Store::new();
    let archive = archive();
    let (url, server) = serve(vec![
        reply(None, "200 OK", &archive),
        reply(None, "200 OK", &archive),
    ])
    .await;
    let target = root.0.join("fixture");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("old"), b"prior").unwrap();
    let mut def = bare(&url);
    def.archive_required_files = Some(&["weights.onnx"]);
    let mut pins = Manifest {
        payload: Some(pin(&vec![0; archive.len()])),
        files: BTreeMap::from([("weights.onnx".into(), pin(DATA))]),
    };
    assert!(
        install(&def, &pins, &root.0, |_| {})
            .await
            .unwrap_err()
            .contains("SHA-256")
    );
    pins.payload = Some(pin(&archive));
    pins.files
        .insert("weights.onnx".into(), pin(b"wrong-bytes"));
    assert!(
        install(&def, &pins, &root.0, |_| {})
            .await
            .unwrap_err()
            .contains("SHA-256")
    );
    assert_eq!(fs::read(target.join("old")).unwrap(), b"prior");
    pins.files.insert("weights.onnx".into(), pin(DATA));
    // Reuses the fully verified compressed archive without another request.
    install(&def, &pins, &root.0, |_| {}).await.unwrap();
    assert_eq!(fs::read(target.join("weights.onnx")).unwrap(), DATA);
    server.await.unwrap();
}

#[tokio::test]
async fn admission_reserves_the_entire_bundle_and_archive_expansion_before_http() {
    let root = Store::new();
    let mut def = bare("invalid-url");
    let mut pins = Manifest::default();
    let free = fs2::available_space(&root.0).unwrap();
    let mut large = pin(DATA);
    large.bytes = free / 2 + (1 << 30);
    pins.files = BTreeMap::from([("a".into(), large.clone()), ("b".into(), large)]);
    def.component_required_files = Some(&["a", "b"]);
    assert!(
        install(&def, &pins, &root.0, |_| {})
            .await
            .unwrap_err()
            .contains("Insufficient model storage")
    );
    def.component_required_files = None;
    def.archive_required_files = Some(&["a"]);
    pins.payload = Some(pin(DATA));
    assert!(
        install(&def, &pins, &root.0, |_| {})
            .await
            .unwrap_err()
            .contains("Insufficient model storage")
    );
}

#[test]
fn interrupted_directory_swap_recovers_the_old_install_under_exclusive_claim() {
    let store = Store::new();
    let target = store.0.join("fixture");
    let claim = Workspace::claim(&store.0, "fixture").unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("old"), DATA).unwrap();
    fs::rename(&target, store.0.join(".fixture.transfer/previous")).unwrap();
    assert!(Workspace::claim(&store.0, "fixture").is_err());
    drop(claim);
    let _next = Workspace::claim(&store.0, "fixture").unwrap();
    assert_eq!(fs::read(target.join("old")).unwrap(), DATA);
}

#[test]
fn each_compiled_catalog_entry_has_complete_integrity_metadata() {
    for def in MODELS {
        let pins = manifest(def).unwrap();
        pins.check(def).unwrap();
        if def.url.starts_with("https://huggingface.co/") {
            let rev = def
                .url
                .split_once("/resolve/")
                .unwrap()
                .1
                .split('/')
                .next()
                .unwrap();
            assert_eq!(rev.len(), 40);
            assert!(rev.bytes().all(|c| c.is_ascii_hexdigit()));
        }
    }
}
