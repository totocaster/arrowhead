use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn arrowhead(config: &Path, vault: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arrowhead"))
        .arg("--config")
        .arg(config)
        .arg("--vault")
        .arg(vault)
        .args(args)
        .output()
        .expect("run arrowhead")
}

fn init(config: &Path, vault: &Path, args: &[&str]) -> toml::Value {
    let output = arrowhead(config, vault, &[&["init", "--no-start"][..], args].concat());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    toml::from_str(&fs::read_to_string(config).unwrap()).unwrap()
}

#[test]
fn legacy_config_round_trips_disabled_and_selected_models_by_canonical_vault() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let config = dir.path().join("config.toml");
    // A legacy FTS-only config omits the model. MCP credentials belong to the user.
    let digest = arrowhead_mcp::auth::TokenDigest::hash("sample").to_hex();
    fs::write(
        &config,
        format!("vault = {a:?}\n[mcp]\ntokens = ['{digest}']\n"),
    )
    .unwrap();
    let selected = init(&config, &b, &[]);
    assert_eq!(selected["embedding_model"].as_str(), Some("fast"));
    init(&config, &b, &["--embeddings", "good"]);
    let selected = init(&config, &b.join("../a"), &[]);
    assert!(selected.get("embedding_model").is_none());
    let selected = init(&config, &b, &[]);
    assert_eq!(selected["embedding_model"].as_str(), Some("good"));
    assert_eq!(selected["mcp"]["tokens"][0].as_str(), Some(digest.as_str()));
}

#[test]
fn offline_search_uses_requested_vault_before_preparing_embeddings() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other");
    let vault = dir.path().join("requested");
    fs::create_dir(&other).unwrap();
    fs::create_dir_all(vault.join(".arrowhead")).unwrap();
    // Prevent even a regressed implementation from downloading weights.
    fs::write(vault.join(".arrowhead/models"), "").unwrap();
    let config = dir.path().join("config.toml");
    let status = other.join("status.json");
    fs::write(&status, "invalid status").unwrap();
    let socket = other.join("control.sock");
    fs::write(
        &config,
        format!("vault = {other:?}\nembedding_model = 'good'\n[daemon]\nsocket_path = {socket:?}\nstatus_path = {status:?}\n")
    ).unwrap();
    for mode in ["fts", "semantic", "hybrid"] {
        let output = arrowhead(&config, &vault, &["search", mode, "test"]);
        assert!(!output.status.success());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            message.contains("requested/.arrowhead/daemon/control.sock"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn fts_only_context_and_failed_search_preserve_existing_vectors() -> anyhow::Result<()> {
    use arrowhead_core::{
        NoteRecord,
        embeddings::{EmbeddingDescriptor, EmbeddingRecord, EmbeddingStore},
        metadata::MetadataExtraction,
        sqlite::IndexDatabase,
    };
    use chrono::Utc;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path();
    let config = vault.join("config.toml");
    fs::write(vault.join("Plan.md"), "A plan").unwrap();
    init(&config, vault, &["--fts-only"]);
    fs::write(vault.join(".arrowhead/models"), "")?;
    let database = Arc::new(IndexDatabase::open(vault.join(".arrowhead/index.db"))?);
    let descriptor = EmbeddingDescriptor::resolve("good")?;
    let (writer, _) = EmbeddingStore::bootstrap(Arc::clone(&database), &descriptor).await?;
    let indexed_at = Utc::now();
    let note = NoteRecord::new("Plan", "Plan.md", indexed_at, "A plan".to_string());
    database.upsert_note(&note, &MetadataExtraction::default(), &[], indexed_at)?;
    let vector = vec![0.25; descriptor.dimension()];
    writer
        .upsert_embeddings(&[EmbeddingRecord {
            note_id: "Plan".into(),
            vector: vector.clone(),
            indexed_at,
        }])
        .await?;
    let output = arrowhead(&config, vault, &["context", "note", "Plan", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for mode in ["semantic", "hybrid"] {
        let output = arrowhead(&config, vault, &["search", mode, "Plan"]);
        assert!(!output.status.success());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("embeddings are disabled"), "{message}");
    }
    assert_eq!(writer.vector_for_note("Plan").await?, Some(vector));
    Ok(())
}
