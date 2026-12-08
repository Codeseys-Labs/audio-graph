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

#[tokio::test]
async fn pooled_downloads_reuse_tcp_across_separate_verified_installs_and_cdn_redirects() {
    if crate::http_client::test_server::run_in_direct_child() {
        return;
    }
    use crate::http_client::test_server::{Server, ok};
    let cdn = Server::start(|_| ok("model-bytes")).await;
    let location = cdn.url.clone();
    let host = Server::start(move |_| {
        format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}/bytes\r\nContent-Length: 0\r\n\r\n")
    }).await;
    let pins = Manifest {
        payload: Some(pin(DATA)),
        ..Default::default()
    };
    for path in ["one", "two"] {
        let store = Store::new();
        let url = format!("{}/{path}", host.url);
        install(&bare(&url), &pins, &store.0, |_| {}).await.unwrap();
        assert_eq!(fs::read(store.0.join("fixture")).unwrap(), DATA);
    }
    let starts = host.requests();
    assert_eq!(
        starts.iter().map(|r| r.target.as_str()).collect::<Vec<_>>(),
        ["/one", "/two"]
    );
    for requests in [starts, cdn.requests()] {
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].peer, requests[1].peer,
            "one accepted TCP socket per origin"
        );
        assert!(
            requests
                .iter()
                .all(|r| r.authorization.is_none() && r.body.is_empty())
        );
    }
}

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
    archive_with(&["upstream/weights.onnx"])
}

fn archive_with(names: &[&str]) -> Vec<u8> {
    let mut tar = tar::Builder::new(bzip2::write::BzEncoder::new(
        Vec::new(),
        bzip2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(DATA.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    for name in names {
        tar.append_data(&mut header, name, DATA).unwrap();
    }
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
fn model_claim_refuses_a_competing_process_until_release() {
    use crate::storage_roots::test_root;
    const EXPECT: &str = "AUDIOGRAPH_TEST_MODEL_CLAIM_EXPECT";
    if let Some(expect) = std::env::var_os(EXPECT) {
        let root = PathBuf::from(std::env::var_os(test_root::PROCESS_PARENT_ENV).unwrap());
        test_root::assert_owned(&root);
        let result = Workspace::claim(&root, "fixture");
        if expect == "held" {
            assert!(
                result
                    .err()
                    .expect("competing claim refused")
                    .contains("Could not claim model fixture")
            );
        } else {
            result.unwrap();
        }
        return;
    }

    let store = Store::new();
    let claim = Workspace::claim(&store.0, "fixture").unwrap();
    let run_child = |expect| {
        let result = test_root::child_command(&store.0)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(EXPECT, expect)
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    };
    run_child("held");
    drop(claim);
    run_child("released");
}

fn write_bundle(dir: &Path, files: &[(&str, &[u8])]) {
    for &(name, bytes) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

#[test]
fn restart_discovery_restores_the_local_name_before_considering_roaming() {
    use crate::storage_roots::test_root;
    const EXIT_BETWEEN_RENAMES: &str = "AUDIOGRAPH_TEST_EXIT_BETWEEN_MODEL_RENAMES";
    let name = DIAR_SEG_PYANNOTE_DIR;
    if std::env::var_os(EXIT_BETWEEN_RENAMES).is_some() {
        let local = PathBuf::from(std::env::var_os(test_root::PROCESS_PARENT_ENV).unwrap());
        test_root::assert_owned(&local);
        let _claim = Workspace::claim(&local, name).unwrap();
        let workspace = local.join(format!(".{name}.transfer"));
        write_bundle(&workspace.join("ready"), &[("weights", b"new")]);
        fs::rename(local.join(name), workspace.join("previous")).unwrap();
        std::process::exit(71); // The OS must release the claim without running Drop.
    }
    crate::user_data::in_private_test_process(|| {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().identifier = "com.audiograph.swap-fixture".into();
        let app = tauri::test::mock_builder().build(context).unwrap();
        let local = resolve_models_dir(app.handle()).unwrap();
        assert_eq!(
            crate::storage_roots::model_path(&local, name),
            local.join(name)
        );
        assert!(!local.exists(), "a fresh lookup created the store");
        #[cfg(windows)]
        let roaming = crate::storage_roots::legacy_models_root(&local).unwrap();
        #[cfg(windows)]
        {
            write_bundle(&roaming.join(name), &[("weights", b"roaming")]);
            assert_eq!(
                crate::storage_roots::model_path(&local, name),
                roaming.join(name)
            );
            assert!(
                !local.exists(),
                "a roaming-only lookup created the local store"
            );
        }
        let target = local.join(name);
        for file in DIAR_SEG_PYANNOTE_REQUIRED_FILES {
            write_bundle(&target, &[(file, b"local")]);
        }
        let workspace = local.join(format!(".{name}.transfer"));
        let child = test_root::child_command(&local)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(EXIT_BETWEEN_RENAMES, "1")
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(71),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(!target.exists());

        let listed = list_models(app.handle())
            .unwrap()
            .into_iter()
            .find(|model| model.filename == name)
            .unwrap();
        assert!(listed.is_downloaded && listed.is_valid);
        assert_eq!(Path::new(listed.local_path.as_deref().unwrap()), target);
        assert_eq!(
            fs::read(target.join(DIAR_SEG_PYANNOTE_FILE)).unwrap(),
            b"local"
        );
        assert_eq!(fs::read(workspace.join("ready/weights")).unwrap(), b"new");
        #[cfg(windows)]
        {
            assert_eq!(
                fs::read(roaming.join(name).join("weights")).unwrap(),
                b"roaming"
            );
        }
    });
}

#[test]
fn restart_discovery_does_not_roll_back_an_active_publisher() {
    let store = Store::new();
    let root = store.0.clone();
    let target = root.join("fixture");
    write_bundle(&target, &[("weights", b"old")]);
    let claim = Workspace::claim(&root, "fixture").unwrap();
    let workspace = root.join(".fixture.transfer");
    let stage = workspace.join("ready");
    write_bundle(&stage, &[("weights", b"new")]);
    fs::rename(&target, workspace.join("previous")).unwrap();

    let (started, waiting) = std::sync::mpsc::channel();
    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        started.send(()).unwrap();
        let path = crate::storage_roots::model_path(&root, "fixture");
        send.send(fs::read(path.join("weights"))).unwrap();
    });
    waiting.recv().unwrap();
    let early = receive.recv_timeout(Duration::from_millis(100)).ok();
    assert!(
        !target.exists(),
        "lookup moved the active publisher's backup"
    );
    fs::rename(stage, &target).unwrap();
    // A writer still owns the claim during cleanup or a subsequent transfer.
    let observed = early.unwrap_or_else(|| receive.recv_timeout(Duration::from_secs(5)).unwrap());
    drop(claim);
    reader.join().unwrap();
    assert_eq!(observed.unwrap(), b"new");
}

#[tokio::test]
async fn restart_reuses_staged_components_and_verified_parts_offline() {
    let names = &["a", "sub/b"];
    let mut def = bare("offline");
    def.component_required_files = Some(names);
    let pins = Manifest {
        files: BTreeMap::from([("a".into(), pin(b"new-a")), ("sub/b".into(), pin(b"new-b"))]),
        ..Default::default()
    };
    for all_staged in [false, true] {
        let store = Store::new();
        let root = &store.0;
        let target = root.join("fixture");
        write_bundle(&target, &[("old", b"old")]);
        let claim = Workspace::claim(root, "fixture").unwrap();
        let workspace = root.join(".fixture.transfer");
        let stage = workspace.join("ready");
        write_bundle(
            &stage,
            &[("a", b"new-a"), ("unexpected", b"do not publish")],
        );
        if all_staged {
            write_bundle(&stage, &[("sub/b", b"new-b")]);
            fs::rename(&target, workspace.join("previous")).unwrap();
        } else {
            fs::write(
                workspace.join(format!("1-{}.part", pin(b"new-b").sha256)),
                b"new-b",
            )
            .unwrap();
        }
        drop(claim);
        install(&def, &pins, root, |_| {}).await.unwrap();
        assert_eq!(fs::read(target.join("a")).unwrap(), b"new-a");
        assert_eq!(fs::read(target.join("sub/b")).unwrap(), b"new-b");
        assert!(!target.join("unexpected").exists());
        assert!(!Workspace::has_partial(root, "fixture"));
    }
}

#[tokio::test]
async fn restart_rechecks_staged_hashes_before_replacing_the_old_model() {
    let store = Store::new();
    let root = &store.0;
    let mut def = bare("offline");
    def.component_required_files = Some(&["a", "b"]);
    let pins = Manifest {
        files: BTreeMap::from([("a".into(), pin(b"new-a")), ("b".into(), pin(b"new-b"))]),
        ..Default::default()
    };
    let target = root.join("fixture");
    write_bundle(&target, &[("old", b"old")]);
    let claim = Workspace::claim(root, "fixture").unwrap();
    let workspace = root.join(".fixture.transfer");
    write_bundle(
        &workspace.join("ready"),
        &[("a", b"new-a"), ("b", b"WRONG")],
    );
    fs::rename(&target, workspace.join("previous")).unwrap();
    drop(claim);
    assert!(install(&def, &pins, root, |_| {}).await.is_err());
    assert_eq!(fs::read(target.join("old")).unwrap(), b"old");
    // The verified component survived the failed retry; only b needs a response.
    let (url, server) = serve(vec![reply(None, "200 OK", b"new-b")]).await;
    def.url = &url;
    install(&def, &pins, root, |_| {}).await.unwrap();
    server.await.unwrap();
    assert_eq!(fs::read(target.join("a")).unwrap(), b"new-a");
    assert_eq!(fs::read(target.join("b")).unwrap(), b"new-b");
}

#[tokio::test]
async fn restart_publishes_a_complete_archive_stage_without_fetch_or_expansion() {
    let store = Store::new();
    let root = &store.0;
    let mut def = bare("offline");
    def.archive_required_files = Some(&["weights.onnx"]);
    let pins = Manifest {
        payload: Some(pin(&archive())),
        files: BTreeMap::from([("weights.onnx".into(), pin(DATA))]),
    };
    let claim = Workspace::claim(root, "fixture").unwrap();
    let stage = root.join(".fixture.transfer/ready");
    write_bundle(&stage, &[("weights.onnx", DATA)]);
    drop(claim);
    install(&def, &pins, root, |_| {}).await.unwrap();
    assert_eq!(fs::read(root.join("fixture/weights.onnx")).unwrap(), DATA);
}

#[tokio::test]
async fn restart_does_not_publish_files_from_a_rejected_archive() {
    let store = Store::new();
    let archive = archive_with(&["upstream/weights.onnx", "upstream/unexpected"]);
    let (url, server) = serve(vec![reply(None, "200 OK", &archive)]).await;
    let mut def = bare(&url);
    def.archive_required_files = Some(&["weights.onnx"]);
    let pins = Manifest {
        payload: Some(pin(&archive)),
        files: BTreeMap::from([("weights.onnx".into(), pin(DATA))]),
    };
    let target = store.0.join("fixture");
    write_bundle(&target, &[("old", b"old")]);
    for _ in 0..2 {
        let error = install(&def, &pins, &store.0, |_| {}).await.unwrap_err();
        assert!(error.contains("Unexpected model archive member"), "{error}");
        assert_eq!(fs::read(target.join("old")).unwrap(), b"old");
    }
    server.await.unwrap();
}

#[test]
fn restart_discard_removes_a_stage_only_download_under_the_filename_claim() {
    let store = Store::new();
    let root = &store.0;
    let claim = Workspace::claim(root, "fixture").unwrap();
    let stage = root.join(".fixture.transfer/ready");
    write_bundle(&stage, &[("a", b"staged")]);
    assert!(Workspace::has_partial(root, "fixture"));
    assert!(Workspace::claim(root, "fixture").is_err());
    drop(claim);
    let next = Workspace::claim(root, "fixture").unwrap();
    assert!(next.discard_partials().unwrap());
    assert!(!stage.exists());
    assert!(!Workspace::has_partial(root, "fixture"));
    assert!(root.join(".fixture.transfer/lock").is_file());
}

#[cfg(windows)]
#[tokio::test]
async fn unreadable_verified_component_survives_for_offline_retry() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
    let mut def = bare("offline");
    def.component_required_files = Some(&["a"]);
    let pins = Manifest {
        files: BTreeMap::from([("a".into(), pin(DATA))]),
        ..Default::default()
    };
    for staged in [true, false] {
        let store = Store::new();
        let target = store.0.join(def.filename);
        write_bundle(&target, &[("a", b"old")]);
        let claim = Workspace::claim(&store.0, def.filename).unwrap();
        let workspace = store.0.join(".fixture.transfer");
        let file = if staged {
            fs::create_dir(workspace.join("ready")).unwrap();
            workspace.join("ready/a")
        } else {
            workspace.join(format!("0-{}.part", pin(DATA).sha256))
        };
        fs::write(&file, DATA).unwrap();
        drop(claim);
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_DELETE.0)
            .open(&file)
            .unwrap();
        assert!(fs::File::open(&file).is_err());
        assert!(install(&def, &pins, &store.0, |_| {}).await.is_err());
        assert_eq!(fs::read(target.join("a")).unwrap(), b"old");
        drop(held);
        assert_eq!(fs::read(&file).unwrap(), DATA);
        install(&def, &pins, &store.0, |_| {}).await.unwrap();
        assert_eq!(fs::read(target.join("a")).unwrap(), DATA);
    }
}

#[tokio::test]
async fn cached_archive_retry_reclaims_compressed_partial_after_publication() {
    let store = Store::new();
    let mut def = bare("offline");
    def.archive_required_files = Some(&["weights.onnx"]);
    let archive = archive();
    let pins = Manifest {
        payload: Some(pin(&archive)),
        files: BTreeMap::from([("weights.onnx".into(), pin(DATA))]),
    };
    let claim = Workspace::claim(&store.0, def.filename).unwrap();
    let workspace = store.0.join(".fixture.transfer");
    let target = store.0.join(def.filename);
    write_bundle(&workspace.join("previous"), &[("weights.onnx", b"old")]);
    write_bundle(&target, &[("weights.onnx", DATA)]);
    let part = workspace.join(format!("0-{}.part", pin(&archive).sha256));
    fs::write(&part, archive).unwrap();
    drop(claim);
    install(&def, &pins, &store.0, |_| {}).await.unwrap();
    assert_eq!(fs::read(target.join("weights.onnx")).unwrap(), DATA);
    assert!(!Workspace::has_partial(&store.0, def.filename));
    assert!(!workspace.join("previous").exists());
}

#[cfg(windows)]
#[tokio::test]
async fn restart_after_windows_denies_publication_preserves_both_installations() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ};
    let store = Store::new();
    let root = &store.0;
    let (url, server) = serve(vec![reply(None, "200 OK", DATA)]).await;
    let mut def = bare(&url);
    def.component_required_files = Some(&["a"]);
    let pins = Manifest {
        files: BTreeMap::from([("a".into(), pin(DATA))]),
        ..Default::default()
    };
    let target = root.join("fixture");
    write_bundle(&target, &[("a", b"old")]);
    let mut deny_rename = fs::OpenOptions::new();
    deny_rename
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .share_mode(FILE_SHARE_READ.0);
    let held = deny_rename.open(&target).unwrap();
    assert!(install(&def, &pins, root, |_| {}).await.is_err());
    server.await.unwrap();
    assert_eq!(fs::read(target.join("a")).unwrap(), b"old");
    assert_eq!(
        fs::read(root.join(".fixture.transfer/ready/a")).unwrap(),
        DATA
    );
    drop(held);
    def.url = "offline";
    // Now let the first rename succeed but deny the second. Publication
    // must roll the backup back into place and retain the verified stage.
    let held = deny_rename
        .open(root.join(".fixture.transfer/ready"))
        .unwrap();
    let error = install(&def, &pins, root, |_| {}).await.unwrap_err();
    assert!(
        error.contains("Could not publish verified model directory"),
        "{error}"
    );
    assert_eq!(fs::read(target.join("a")).unwrap(), b"old");
    assert!(!root.join(".fixture.transfer/previous").exists());
    drop(held);
    install(&def, &pins, root, |_| {}).await.unwrap();
    assert_eq!(fs::read(target.join("a")).unwrap(), DATA);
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

#[cfg(any(windows, unix))]
fn link_directory(parent: &Path, name: &str, destination: &Path) {
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/j", name])
            .arg(destination.components().collect::<PathBuf>())
            .current_dir(parent)
            .output()
            .unwrap()
            .status
            .success()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(destination, parent.join(name)).unwrap();
}

#[cfg(any(windows, unix))]
#[tokio::test]
async fn dangling_laya_link_is_listed_as_invalid_and_can_be_deleted() {
    let mut ctx = tauri::test::mock_context(tauri::test::noop_assets());
    ctx.config_mut().identifier = format!("ag.laya-link-{}", uuid::Uuid::new_v4());
    let app = tauri::test::mock_builder().build(ctx).unwrap();
    let root = get_models_dir(app.handle()).unwrap();
    let backing = root.join("original");
    let detached = root.join("detached");
    for attempt_download in [false, true] {
        write_laya_files(&backing, LAYA_BUNDLE_FILES, b"custom");
        link_directory(&root, LAYA_ENGLISH, Path::new("original"));
        fs::rename(&backing, &detached).unwrap();
        let model = list_models(app.handle())
            .unwrap()
            .into_iter()
            .find(|model| model.filename == LAYA_ENGLISH)
            .unwrap();
        assert!(model.is_downloaded && !model.is_valid);
        if attempt_download {
            let error = laya_install_without_http(&root, LAYA_ENGLISH)
                .await
                .unwrap_err();
            assert!(error.contains("delete"), "{error}");
        }
        delete_model(app.handle(), LAYA_ENGLISH).unwrap();
        assert_eq!(
            fs::symlink_metadata(root.join(LAYA_ENGLISH))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(fs::read(detached.join("laya.onnx")).unwrap(), b"custom");
        fs::rename(&detached, &backing).unwrap();
    }
}

#[cfg(any(windows, unix))]
#[tokio::test]
async fn restart_does_not_follow_a_workspace_or_stage_directory_link() {
    let store = Store::new();
    let root = store.0.join("models");
    fs::create_dir(&root).unwrap();
    let foreign = store.0.join("other-profile");
    write_bundle(
        &foreign,
        &[("previous/a", b"old"), ("lock", b""), ("keep", DATA)],
    );
    link_directory(&root, ".fixture.transfer", Path::new("../other-profile"));
    assert!(!crate::storage_roots::model_path(&root, "fixture").exists());
    assert!(Workspace::claim(&root, "fixture").is_err());
    let workspace = root.join(".fixture.transfer");
    remove_path(&workspace).unwrap();

    let claim = Workspace::claim(&root, "fixture").unwrap();
    let stage = workspace.join("ready");
    fs::create_dir(&stage).unwrap();
    link_directory(&stage, "sub", Path::new("../../../other-profile"));
    drop(claim);
    let mut def = bare("offline");
    def.component_required_files = Some(&["sub/keep"]);
    let pins = Manifest {
        files: BTreeMap::from([("sub/keep".into(), pin(DATA))]),
        ..Default::default()
    };
    assert!(install(&def, &pins, &root, |_| {}).await.is_err());
    assert!(!root.join("fixture").exists());
    assert_eq!(fs::read(foreign.join("previous/a")).unwrap(), b"old");
    assert_eq!(fs::read(foreign.join("keep")).unwrap(), DATA);
    assert_eq!(fs::read_dir(&foreign).unwrap().count(), 3);
}
