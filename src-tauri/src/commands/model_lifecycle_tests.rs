use super::*;
use serde_json::{Value, json};
use tauri::{Manager, ipc::CallbackFn};

#[test]
fn model_lifecycle_ipc() {
    crate::user_data::in_private_test_process(|| {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().identifier = "com.audiograph.model-lifecycle-fixture".into();
        let app = tauri::test::mock_builder()
            .manage(AppState::new())
            .invoke_handler(tauri::generate_handler![
                load_llm_model,
                unload_llm_model,
                unload_local_model,
                download_model_cmd,
                delete_model_cmd
            ])
            .build(context)
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let invoke = |cmd: &str, body: Value| {
            tauri::test::get_ipc_response(
                &window,
                tauri::webview::InvokeRequest {
                    cmd: cmd.into(),
                    callback: CallbackFn(0),
                    error: CallbackFn(1),
                    url: if cfg!(windows) {
                        "http://tauri.localhost"
                    } else {
                        "tauri://localhost"
                    }
                    .parse()
                    .unwrap(),
                    body: tauri::ipc::InvokeBody::Json(body),
                    headers: Default::default(),
                    invoke_key: tauri::test::INVOKE_KEY.into(),
                },
            )
            .unwrap_or_else(|error| panic!("{cmd} failed: {error}"))
            .deserialize::<String>()
            .unwrap()
        };
        let empty_llm = if cfg!(feature = "llm-llama") {
            "already_unloaded"
        } else {
            "unsupported"
        };
        assert_eq!(invoke("unload_llm_model", json!({})), empty_llm);
        assert_eq!(
            invoke("unload_local_model", json!({"slot":"llm"})),
            empty_llm
        );
        assert_eq!(
            invoke("unload_local_model", json!({"slot":"stt_live"})),
            "unsupported"
        );
        assert_eq!(
            invoke("unload_local_model", json!({"slot":"decision"})),
            if cfg!(any(feature = "decision-laya", feature = "decision-d3")) {
                "already_unloaded"
            } else {
                "unsupported"
            }
        );
        let state = app.state::<AppState>();
        #[cfg(feature = "llm-llama")]
        {
            let _load = state.llm_engine.lock().unwrap();
            assert_eq!(invoke("unload_llm_model", json!({})), "busy");
        }
        let root = crate::models::get_models_dir(app.handle()).unwrap();
        #[cfg(windows)]
        let previous = crate::storage_roots::app_data_root(app.handle())
            .unwrap()
            .join("models");
        #[cfg(not(windows))]
        let previous = root.clone();
        #[cfg(windows)]
        assert_ne!(previous, root);
        let bundle = previous.join(crate::models::LAYA_MULTILINGUAL);
        for name in audio_graph_decision_engine::LAYA_BUNDLE_FILES {
            let file = bundle.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"imported").unwrap();
        }
        std::fs::write(root.join(crate::models::LLM_MODEL_FILENAME), b"placeholder").unwrap();
        let listed = crate::models::list_models(app.handle()).unwrap();
        let listed_path = |name| {
            listed
                .iter()
                .find(|m| m.filename == name)
                .unwrap()
                .local_path
                .as_deref()
                .unwrap()
        };
        assert_eq!(
            std::path::Path::new(listed_path(crate::models::LAYA_MULTILINGUAL)),
            bundle
        );
        assert_eq!(
            std::path::Path::new(listed_path(crate::models::LLM_MODEL_FILENAME)),
            root.join(crate::models::LLM_MODEL_FILENAME)
        );
        let installed = invoke(
            "download_model_cmd",
            json!({"modelFilename":crate::models::LAYA_MULTILINGUAL}),
        );
        assert_eq!(std::path::Path::new(&installed), bundle);
        assert!(state.downloads_in_flight.lock().unwrap().is_empty());

        let transfer_dir = format!(".{}.transfer", crate::models::LAYA_MULTILINGUAL);
        #[cfg(windows)]
        std::fs::create_dir_all(root.join(crate::models::LAYA_MULTILINGUAL)).unwrap();
        for reserved in [
            transfer_dir.to_uppercase(),
            format!("{}.importing", crate::models::LAYA_MULTILINGUAL),
        ] {
            assert_eq!(
                crate::models::delete_model(app.handle(), &reserved).unwrap_err(),
                "Invalid filename"
            );
        }
        invoke(
            "delete_model_cmd",
            json!({"modelFilename":crate::models::LAYA_MULTILINGUAL}),
        );
        assert!(!bundle.exists());
        assert!(!root.join(crate::models::LAYA_MULTILINGUAL).exists());

        // An interrupted download can have a retained prefix and no installation.
        let filename = crate::models::MOONSHINE_TINY_STREAMING_EN;
        let workspace = root.join(format!(".{filename}.transfer"));
        std::fs::create_dir(&workspace).unwrap();
        let prefix = workspace.join(format!("0-{}.part", "a".repeat(64)));
        std::fs::write(&prefix, b"retained prefix").unwrap();
        let listed_prefix = || {
            let model = crate::models::list_models(app.handle())
                .unwrap()
                .into_iter()
                .find(|m| m.filename == filename)
                .unwrap();
            (model.is_downloaded, model.has_partial_download)
        };
        assert_eq!(listed_prefix(), (false, true));
        let held = std::fs::File::create(workspace.join("lock")).unwrap();
        held.try_lock().unwrap();
        assert!(crate::models::delete_model(app.handle(), filename).is_err());
        assert_eq!(std::fs::read(&prefix).unwrap(), b"retained prefix");
        drop(held);
        invoke("delete_model_cmd", json!({"modelFilename": filename}));
        assert!(!prefix.exists());
        assert!(workspace.join("lock").is_file());
        assert_eq!(listed_prefix(), (false, false));
        assert!(crate::models::delete_model(app.handle(), filename).is_err());

        if std::env::var("AG_MODEL_CATALOG_SMOKE").as_deref() == Ok("1") {
            for filename in [
                crate::models::DIAR_EMB_TITANET_FILENAME,
                crate::models::DIAR_SEG_PYANNOTE_DIR,
                crate::models::MOONSHINE_TINY_STREAMING_EN,
            ] {
                let result = invoke("download_model_cmd", json!({"modelFilename":filename}));
                assert_eq!(std::path::Path::new(&result), root.join(filename));
            }
        }

        // Optional native CPU smoke with the catalog's pinned LFM2 GGUF.
        #[cfg(feature = "llm-llama")]
        if let Some(source) = std::env::var_os("AG_LIFECYCLE_TEST_GGUF") {
            let target = root.join(crate::models::LLM_MODEL_FILENAME);
            std::fs::copy(source, &target).unwrap();
            assert_eq!(
                std::path::Path::new(&invoke(
                    "download_model_cmd",
                    json!({"modelFilename":crate::models::LLM_MODEL_FILENAME})
                )),
                target
            );
            invoke("load_llm_model", json!({}));
            assert_eq!(
                state
                    .local_resource_scheduler
                    .try_snapshot()
                    .unwrap()
                    .idle_residents,
                1
            );
            assert_eq!(
                invoke("unload_local_model", json!({"slot":"llm"})),
                "unloaded"
            );
            assert_eq!(
                state
                    .local_resource_scheduler
                    .try_snapshot()
                    .unwrap()
                    .reserved_ram_bytes,
                0
            );
            assert_eq!(invoke("unload_llm_model", json!({})), "already_unloaded");
        }
    });
}
