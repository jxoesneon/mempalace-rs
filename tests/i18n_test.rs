use mempalace_rs::i18n::{available_languages, I18n, Locale};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn locale_asset(file: &str) -> Value {
    let path = root().join("src/i18n").join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("{} is not valid JSON: {err}", path.display()))
}

fn sorted_keys(value: &Value, section: &str) -> BTreeSet<String> {
    value[section]
        .as_object()
        .unwrap_or_else(|| panic!("missing object section {section}"))
        .keys()
        .cloned()
        .collect()
}

#[test]
fn new_locale_assets_are_valid_and_have_upstream_core_coverage() {
    let expected_terms: BTreeSet<String> = [
        "palace", "wing", "hall", "closet", "drawer", "mine", "search", "status", "init", "repair",
        "migrate", "entity", "topic",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let expected_cli: BTreeSet<String> = [
        "mine_start",
        "mine_complete",
        "mine_skip",
        "search_no_results",
        "search_results",
        "status_palace",
        "status_wings",
        "status_closets",
        "status_drawers",
        "init_complete",
        "init_exists",
        "repair_complete",
        "migrate_complete",
        "no_palace",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    for file in ["hi.json", "id.json", "it.json", "ko.json", "zh-TW.json"] {
        let asset = locale_asset(file);
        assert_eq!(sorted_keys(&asset, "terms"), expected_terms, "{file} terms");
        assert_eq!(sorted_keys(&asset, "cli"), expected_cli, "{file} cli");
        assert!(asset["aaak"]["instruction"].as_str().unwrap().len() > 20);
    }
}

#[test]
fn new_locales_load_and_translate_core_cli_strings() {
    assert_eq!(Locale::from_code("hi"), Some(Locale::Hi));
    assert_eq!(Locale::from_code("id"), Some(Locale::Id));
    assert_eq!(Locale::from_code("it"), Some(Locale::It));
    assert_eq!(Locale::from_code("ko"), Some(Locale::Ko));
    assert_eq!(Locale::from_code("zh-TW"), Some(Locale::ZhTw));
    assert_eq!(Locale::from_code("ZH-tw"), Some(Locale::ZhTw));

    for code in ["hi", "id", "it", "ko", "zh-TW"] {
        assert!(
            available_languages().contains(&code),
            "missing locale {code}"
        );
        let locale = Locale::from_code(code).unwrap();
        let i18n = I18n::new(locale);
        for key in [
            "terms.palace",
            "terms.wing",
            "terms.closet",
            "terms.drawer",
            "cli.status_palace",
            "cli.status_drawers",
            "cli.mine_complete",
            "aaak.instruction",
        ] {
            let translated = i18n.t(key);
            assert_ne!(translated, key, "{code} missing {key}");
            assert!(!translated.is_empty(), "{code} empty {key}");
        }
    }

    assert_eq!(I18n::new(Locale::Ko).t("terms.drawer"), "서랍");
    assert_eq!(I18n::new(Locale::It).t("terms.drawer"), "cassetto");
    assert_eq!(I18n::new(Locale::ZhTw).t("terms.drawer"), "抽屜");
}

#[test]
fn mempalace_lang_ja_status_outputs_japanese_strings() {
    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mempalace-rs"))
        .arg("status")
        .env("MEMPALACE_LANG", "ja")
        .env("MEMPALACE_CONFIG_DIR", temp.path())
        .env("MEMPALACE_EMBEDDER_MODEL", "unknown-test-model")
        .env_remove("MEMPALACE_TEST_MODE")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status failed\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("宮殿:"), "stdout was: {stdout}");
    assert!(stdout.contains("引き出し 0個"), "stdout was: {stdout}");
    assert!(stdout.contains("棟 0個"), "stdout was: {stdout}");
}
