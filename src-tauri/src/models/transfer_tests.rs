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

fn laya_download<'a>(checkpoint: &str, url: &'a str) -> (ModelDef<'a>, Manifest) {
    let catalog = MODELS
        .iter()
        .find(|model| model.filename == checkpoint)
        .unwrap();
    let def = ModelDef { url, ..*catalog };
    let pins = Manifest {
        files: def
            .component_required_files
            .unwrap()
            .iter()
            .map(|file| (file.to_string(), pin(DATA)))
            .collect(),
        ..Default::default()
    };
    (def, pins)
}

fn write_laya_files(dir: &Path, files: &[&str], bytes: &[u8]) {
    for name in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

async fn laya_install_without_http(root: &Path, checkpoint: &str) -> Result<String, String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (def, pins) = laya_download(checkpoint, &url);
    tokio::select! {
        connection = listener.accept() => panic!("unexpected Laya download: {connection:?}"),
        result = install(&def, &pins, root, |_| {}) => result,
    }
}

#[tokio::test]
async fn laya_explicit_import_survives_download_with_hosted_filenames() {
    for (checkpoint, files) in [
        (LAYA_ENGLISH, LAYA_BUNDLE_FILES),
        (LAYA_MULTILINGUAL, LAYA_MULTILINGUAL_FILES),
    ] {
        let store = Store::new();
        let source = store.0.join("source");
        write_laya_files(&source, files, b"local export");
        let imported = install_laya_bundle_into(&store.0, checkpoint, &source).unwrap();
        assert_eq!(
            Path::new(
                &laya_install_without_http(&store.0, checkpoint)
                    .await
                    .unwrap()
            ),
            imported
        );
        for name in files {
            assert_eq!(fs::read(imported.join(name)).unwrap(), b"local export");
        }
        fs::remove_file(imported.join(files[0])).unwrap();
        assert!(
            laya_install_without_http(&store.0, checkpoint)
                .await
                .unwrap_err()
                .contains("delete")
        );
    }
}

#[tokio::test]
async fn laya_legacy_english_import_requires_explicit_deletion_before_pinned_download() {
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().identifier = format!("com.audiograph.laya-test-{}", uuid::Uuid::new_v4());
    let app = tauri::test::mock_builder().build(context).unwrap();
    let root = get_models_dir(app.handle()).unwrap();
    let imported = crate::storage_roots::legacy_models_root(&root)
        .unwrap_or_else(|| root.clone())
        .join(LAYA_ENGLISH);
    write_laya_files(&imported, LAYA_BUNDLE_FILES, b"local-bytes");
    assert!(decision_model_cached(&root, LAYA_ENGLISH));
    let error = laya_install_without_http(&root, LAYA_ENGLISH)
        .await
        .unwrap_err();
    assert!(error.contains("delete"), "{error}");
    assert_eq!(
        fs::read(imported.join("laya.onnx")).unwrap(),
        b"local-bytes"
    );
    assert!(decision_model_cached(&root, LAYA_ENGLISH));

    delete_model(app.handle(), LAYA_ENGLISH).unwrap();
    assert!(!imported.exists());
    let target = root.join(LAYA_ENGLISH);
    let replies = LAYA_BUNDLE_FILES
        .iter()
        .map(|_| reply(None, FULL, DATA))
        .collect();
    let (url, server) = serve(replies).await;
    let (def, pins) = laya_download(LAYA_ENGLISH, &url);
    install(&def, &pins, &root, |_| {}).await.unwrap();
    server.await.unwrap();
    for file in LAYA_BUNDLE_FILES {
        assert_eq!(fs::read(target.join(file)).unwrap(), DATA);
    }
    laya_install_without_http(&root, LAYA_ENGLISH)
        .await
        .unwrap();
    fs::write(target.join("laya.onnx"), b"wrong-bytes").unwrap();
    assert!(
        laya_install_without_http(&root, LAYA_ENGLISH)
            .await
            .unwrap_err()
            .contains("delete")
    );
}

#[tokio::test]
async fn laya_mixed_multilingual_verifies_the_files_selected_for_loading() {
    let store = Store::new();
    let target = store.0.join(LAYA_MULTILINGUAL);
    write_laya_files(&target, LAYA_BUNDLE_FILES, b"local export");
    fs::write(target.join("model-fp32.onnx"), b"stray").unwrap();
    assert_eq!(
        LayaLayout::detect(LAYA_MULTILINGUAL, &target),
        Some(LayaLayout::Export)
    );
    assert!(decision_model_cached(&store.0, LAYA_MULTILINGUAL));
    laya_install_without_http(&store.0, LAYA_MULTILINGUAL)
        .await
        .unwrap();

    // With both layouts complete, the preferred hosted graph needs its own valid pins.
    write_laya_files(&target, LAYA_MULTILINGUAL_FILES, DATA);
    assert_eq!(
        LayaLayout::detect(LAYA_MULTILINGUAL, &target),
        Some(LayaLayout::HostedMultilingual)
    );
    assert_eq!(
        LayaLayout::detect(LAYA_ENGLISH, &target),
        Some(LayaLayout::Export)
    );
    laya_install_without_http(&store.0, LAYA_MULTILINGUAL)
        .await
        .unwrap();
    fs::write(target.join("model-fp32.onnx"), b"wrong-bytes").unwrap();
    assert!(
        laya_install_without_http(&store.0, LAYA_MULTILINGUAL)
            .await
            .unwrap_err()
            .contains("delete")
    );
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
