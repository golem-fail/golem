use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use golem_parser::fixture::{parse_fixture, resolve_fixture_path, resolve_project_file};
use golem_vars::evaluate::evaluate_generators;
use golem_vars::seed::FakeRng;
use golem_vars::{ScopeLevel, VarValue, VariableStore};

/// Load a fixture and store it under `namespace`, at `ScopeLevel::Fixture`.
///
/// - A `fixture` that starts with `/` is a `.json` or `.toml` file from the
///   project root. The whole parsed file is the value.
/// - Any other `fixture` is a golem fixture in `__fixtures__/`, looked up
///   from `flow_dir` up to `project_root`: its `[vars]`, with `fake:*`
///   generators evaluated, and its own `secret` list.
///
/// `step_secret` is the step's `secret`: `true` masks every value, a list
/// of dotted paths masks those. It adds to a fixture's own list. A path the
/// file does not have is an error, so a typo cannot leave a value unmasked.
pub fn load_fixture_into_store(
    fixture: &str,
    namespace: &str,
    step_secret: Option<&toml::Value>,
    flow_dir: &Path,
    project_root: &Path,
    store: &mut VariableStore,
    rng: &mut FakeRng,
) -> Result<()> {
    let (path, value, mut secret_paths) = if fixture.starts_with('/') {
        let path = resolve_project_file(fixture, project_root)?;
        (path.clone(), read_data_file(&path)?, Vec::new())
    } else {
        let path = resolve_fixture_path(fixture, flow_dir, project_root)?;
        let content = std::fs::read_to_string(&path)?;
        let parsed = parse_fixture(&content)?;
        let vars: Vec<(String, String)> = parsed.vars.into_iter().collect();
        let object: HashMap<String, VarValue> =
            evaluate_generators(&vars, rng)?.into_iter().collect();
        (path, VarValue::Object(object), parsed.secret)
    };
    let shown = shown_path(&path, project_root);

    let mask_all = match step_secret {
        None | Some(toml::Value::Boolean(false)) => false,
        Some(toml::Value::Boolean(true)) => true,
        Some(toml::Value::Array(paths)) => {
            secret_paths.extend(
                paths
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_string),
            );
            false
        }
        Some(_) => anyhow::bail!("secret must be true or a list of paths, such as [\"token\"]"),
    };
    if let Some(missing) = secret_paths.iter().find(|p| value.get_path(p).is_none()) {
        anyhow::bail!(
            "secret names {missing:?}, which {} does not have",
            shown.display()
        );
    }
    if mask_all {
        crate::secrets::register_value(&value, namespace);
    } else {
        for secret in &secret_paths {
            if let Some(v) = value.get_path(secret) {
                crate::secrets::register_value(v, &format!("{namespace}.{secret}"));
            }
        }
    }

    store.set_in_scope(ScopeLevel::Fixture, namespace, value);
    store.set_source(namespace, shown);
    Ok(())
}

/// `path` as the user wrote it: from the project root when it is inside.
fn shown_path(path: &Path, project_root: &Path) -> PathBuf {
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    path.strip_prefix(&root)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Parse a project's `.json` or `.toml` file as plain data.
fn read_data_file(path: &Path) -> Result<VarValue> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let parsed = if path.extension().is_some_and(|e| e == "json") {
        serde_json::from_str::<serde_json::Value>(&text).map(from_json)?
    } else {
        toml::from_str::<toml::Table>(&text).map(|t| from_toml(toml::Value::Table(t)))?
    };
    Ok(parsed)
}

/// A list becomes an object keyed by index, so `${t.items.0}` reaches its
/// first item. A scalar becomes its text, and JSON `null` becomes "".
fn from_json(value: serde_json::Value) -> VarValue {
    use serde_json::Value;
    match value {
        Value::Null => VarValue::string(""),
        Value::Bool(b) => VarValue::string(b.to_string()),
        Value::Number(n) => VarValue::string(n.to_string()),
        Value::String(s) => VarValue::String(s),
        Value::Array(items) => indexed(items.into_iter().map(from_json)),
        Value::Object(map) => {
            VarValue::Object(map.into_iter().map(|(k, v)| (k, from_json(v))).collect())
        }
    }
}

fn from_toml(value: toml::Value) -> VarValue {
    use toml::Value;
    match value {
        Value::String(s) => VarValue::String(s),
        Value::Integer(i) => VarValue::string(i.to_string()),
        Value::Float(f) => VarValue::string(f.to_string()),
        Value::Boolean(b) => VarValue::string(b.to_string()),
        Value::Datetime(d) => VarValue::string(d.to_string()),
        Value::Array(items) => indexed(items.into_iter().map(from_toml)),
        Value::Table(map) => {
            VarValue::Object(map.into_iter().map(|(k, v)| (k, from_toml(v))).collect())
        }
    }
}

fn indexed(items: impl Iterator<Item = VarValue>) -> VarValue {
    VarValue::Object(items.enumerate().map(|(i, v)| (i.to_string(), v)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_vars::Scope;
    use std::fs;
    use tempfile::TempDir;

    fn seeded_rng() -> FakeRng {
        FakeRng::from_seed(42)
    }

    /// Helper: create a __fixtures__ directory and write a fixture file
    fn write_fixture(base_dir: &Path, name: &str, content: &str) {
        let fixture_dir = base_dir.join("__fixtures__");
        let file_path = fixture_dir.join(format!("{name}.toml"));
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent).expect("Failed to create fixture directory");
        }
        fs::write(&file_path, content).expect("Failed to write fixture file");
    }

    #[test]
    fn a_secret_fixture_key_is_masked_and_the_others_are_not() {
        let tmp = TempDir::new().expect("temp dir");
        write_fixture(
            tmp.path(),
            "qa",
            "secret = [\"password\"]\n\n[vars]\nuser = \"qa-user\"\npassword = \"pw-9876\"\n",
        );
        let mut store = VariableStore::new();
        load_fixture_into_store(
            "qa",
            "qa",
            None,
            tmp.path(),
            tmp.path(),
            &mut store,
            &mut seeded_rng(),
        )
        .expect("load");
        assert_eq!(
            golem_common::secrets::mask("qa-user pw-9876"),
            "qa-user ${qa.password}"
        );
    }

    // ---------------------------------------------------------------
    // 1. Load fixture with static vars — vars available under namespace
    // ---------------------------------------------------------------
    #[test]
    fn load_fixture_static_vars_under_namespace() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "new_user",
            "[vars]\nemail = \"alice@example.com\"\npassword = \"s3cret\"\n",
        );

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("new_user", "user", None, dir, dir, &mut store, &mut rng)
            .expect("should load fixture");

        let user = store.resolve("user").expect("user should exist in store");
        let obj = user.as_object().expect("user should be an object");
        assert_eq!(
            obj.get("email"),
            Some(&VarValue::string("alice@example.com"))
        );
        assert_eq!(obj.get("password"), Some(&VarValue::string("s3cret")));
    }

    // ---------------------------------------------------------------
    // 2. Load fixture with fake:* generators — values generated
    // ---------------------------------------------------------------
    #[test]
    fn load_fixture_with_generators() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "gen_user",
            "[vars]\nemail = \"${fake:email}\"\nfirst = \"${fake:address.city}\"\n",
        );

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("gen_user", "user", None, dir, dir, &mut store, &mut rng)
            .expect("should load fixture");

        let user = store.resolve("user").expect("user should exist");
        let obj = user.as_object().expect("user should be an object");

        let email = obj
            .get("email")
            .and_then(|v| v.as_str())
            .expect("email should be a string");
        assert!(email.contains('@'), "email SHALL contain @, got: {email}");

        let first = obj
            .get("first")
            .and_then(|v| v.as_str())
            .expect("first should be a string");
        assert!(!first.is_empty(), "first name SHALL NOT be empty");
    }

    // ---------------------------------------------------------------
    // 3. Fixture vars scoped under namespace (user.email, user.password)
    // ---------------------------------------------------------------
    #[test]
    fn fixture_vars_accessible_via_namespace() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "creds",
            "[vars]\nemail = \"bob@example.com\"\npassword = \"hunter2\"\n",
        );

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("creds", "user", None, dir, dir, &mut store, &mut rng)
            .expect("should load fixture");

        // Access via the VarValue dot-path navigation
        let user_val = store.resolve("user").expect("user should exist");

        let email = user_val
            .get_path("email")
            .and_then(|v| v.as_str())
            .expect("user.email should resolve");
        assert_eq!(email, "bob@example.com");

        let password = user_val
            .get_path("password")
            .and_then(|v| v.as_str())
            .expect("user.password should resolve");
        assert_eq!(password, "hunter2");
    }

    // ---------------------------------------------------------------
    // 4. Fixture not found returns error
    // ---------------------------------------------------------------
    #[test]
    fn fixture_not_found_returns_error() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        let result =
            load_fixture_into_store("nonexistent", "user", None, dir, dir, &mut store, &mut rng);
        assert!(result.is_err(), "SHALL error when fixture not found");
        let err_msg = format!("{}", result.expect_err("should be an error"));
        assert!(
            err_msg.contains("not found"),
            "error should mention 'not found', got: {err_msg}"
        );
    }

    // ---------------------------------------------------------------
    // 5. Loading same fixture twice with different names creates
    //    independent copies
    // ---------------------------------------------------------------
    #[test]
    fn loading_same_fixture_twice_creates_independent_copies() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "person",
            "[vars]\nname = \"Charlie\"\nrole = \"admin\"\n",
        );

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("person", "admin", None, dir, dir, &mut store, &mut rng)
            .expect("first load");
        load_fixture_into_store("person", "viewer", None, dir, dir, &mut store, &mut rng)
            .expect("second load");

        let admin = store.resolve("admin").expect("admin should exist");
        let viewer = store.resolve("viewer").expect("viewer should exist");

        let admin_name = admin
            .get_path("name")
            .and_then(|v| v.as_str())
            .expect("admin.name");
        let viewer_name = viewer
            .get_path("name")
            .and_then(|v| v.as_str())
            .expect("viewer.name");

        assert_eq!(admin_name, "Charlie");
        assert_eq!(viewer_name, "Charlie");
        // They should be equal values but stored independently
        assert_eq!(admin, viewer);
    }

    // ---------------------------------------------------------------
    // 6. Fixture vars accessible via dot-path in store
    // ---------------------------------------------------------------
    #[test]
    fn fixture_vars_accessible_via_dot_path() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "config",
            "[vars]\nhost = \"localhost\"\nport = \"8080\"\n",
        );

        let mut store = VariableStore::new();
        // Also push a flow scope so we can verify fixture scope works alongside others
        let flow_scope = Scope::new(ScopeLevel::Flow);
        store.push_scope(flow_scope);

        let mut rng = seeded_rng();

        load_fixture_into_store("config", "srv", None, dir, dir, &mut store, &mut rng)
            .expect("should load fixture");

        let srv = store.resolve("srv").expect("srv should exist");
        assert_eq!(srv.get_path("host"), Some(&VarValue::string("localhost")));
        assert_eq!(srv.get_path("port"), Some(&VarValue::string("8080")));
    }

    // ---------------------------------------------------------------
    // 7. Empty fixture produces empty object
    // ---------------------------------------------------------------
    #[test]
    fn empty_fixture_produces_empty_object() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(dir, "empty", "[vars]\n");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("empty", "data", None, dir, dir, &mut store, &mut rng)
            .expect("should load empty fixture");

        let data = store.resolve("data").expect("data should exist");
        let obj = data.as_object().expect("data should be an object");
        assert!(obj.is_empty(), "empty fixture SHALL produce empty object");
    }

    // ---------------------------------------------------------------
    // 8. Invalid fixture TOML returns error
    // ---------------------------------------------------------------
    #[test]
    fn invalid_fixture_toml_returns_error() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(dir, "broken", "this is not [[[valid toml");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        let result =
            load_fixture_into_store("broken", "data", None, dir, dir, &mut store, &mut rng);
        assert!(result.is_err(), "SHALL error on invalid TOML");
    }

    // ---------------------------------------------------------------
    // 9. Same seed produces same generated value (deterministic threading
    //    of the caller-supplied rng through evaluate_generators)
    // ---------------------------------------------------------------
    #[test]
    fn same_seed_produces_same_generated_value() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(dir, "gen", "[vars]\nemail = \"${fake:email}\"\n");

        let load_email = || {
            let mut store = VariableStore::new();
            let mut rng = seeded_rng();
            load_fixture_into_store("gen", "user", None, dir, dir, &mut store, &mut rng)
                .expect("should load fixture");
            let user = store.resolve("user").expect("user should exist");
            user.get_path("email")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .expect("user.email should resolve to a string")
        };

        let first = load_email();
        let second = load_email();
        assert_eq!(
            first, second,
            "same seed SHALL produce same generated value"
        );
    }

    // ---------------------------------------------------------------
    // 10. Loading a second fixture into the SAME namespace replaces the
    //     prior object at that namespace (no merge, last write wins)
    // ---------------------------------------------------------------
    #[test]
    fn same_namespace_second_load_replaces_first() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "first",
            "[vars]\nname = \"Alice\"\nonly_first = \"x\"\n",
        );
        write_fixture(dir, "second", "[vars]\nname = \"Bob\"\n");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("first", "user", None, dir, dir, &mut store, &mut rng)
            .expect("first load");
        load_fixture_into_store("second", "user", None, dir, dir, &mut store, &mut rng)
            .expect("second load");

        let user = store.resolve("user").expect("user should exist");
        let obj = user.as_object().expect("user should be an object");
        assert_eq!(
            obj.get("name"),
            Some(&VarValue::string("Bob")),
            "second load SHALL overwrite name"
        );
        assert!(
            obj.get("only_first").is_none(),
            "keys from the first fixture SHALL NOT survive a same-namespace replace"
        );
    }

    // ---------------------------------------------------------------
    // 11. Fixture resolved by walking up from flow_dir to project_root
    //     when it lives in an ancestor's __fixtures__ directory
    // ---------------------------------------------------------------
    #[test]
    fn fixture_resolved_from_ancestor_directory() {
        let tmp = TempDir::new().expect("temp dir");
        let project_root = tmp.path();
        let flow_dir = project_root.join("flows").join("auth");
        fs::create_dir_all(&flow_dir).expect("create flow dir");

        // Fixture lives at project_root, flow runs two levels deeper.
        write_fixture(project_root, "shared", "[vars]\nkey = \"value\"\n");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store(
            "shared",
            "cfg",
            None,
            &flow_dir,
            project_root,
            &mut store,
            &mut rng,
        )
        .expect("should resolve fixture from ancestor");

        let cfg = store.resolve("cfg").expect("cfg should exist");
        assert_eq!(cfg.get_path("key"), Some(&VarValue::string("value")));
    }

    // ---------------------------------------------------------------
    // 12. Subfolder fixture name loads into store under namespace
    // ---------------------------------------------------------------
    #[test]
    fn subfolder_fixture_name_loads() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(dir, "payments/card", "[vars]\npan = \"4242424242424242\"\n");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store(
            "payments/card",
            "card",
            None,
            dir,
            dir,
            &mut store,
            &mut rng,
        )
        .expect("should load subfolder fixture");

        let card = store.resolve("card").expect("card should exist");
        assert_eq!(
            card.get_path("pan"),
            Some(&VarValue::string("4242424242424242"))
        );
    }

    // ---------------------------------------------------------------
    // 13. Non-string var value propagates parse error (vars is
    //     HashMap<String, String>; integer fails deserialization)
    // ---------------------------------------------------------------
    #[test]
    fn non_string_var_value_propagates_error() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(dir, "typed", "[vars]\ncount = 5\n");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        let result = load_fixture_into_store("typed", "data", None, dir, dir, &mut store, &mut rng);
        assert!(
            result.is_err(),
            "non-string var value SHALL propagate as a load error"
        );
        assert!(
            store.resolve("data").is_err(),
            "no namespace SHALL be stored when parsing fails"
        );
    }

    // ---------------------------------------------------------------
    // 14. Unknown generator name propagates as a load error
    // ---------------------------------------------------------------
    #[test]
    fn invalid_generator_propagates_error() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        // `fake:` parses fine (GeneratorDef with an empty name); the error originates in
        // generate_simple, whose `_` arm rejects an empty/unknown name as "unknown generator".
        write_fixture(dir, "badgen", "[vars]\nx = \"${fake:}\"\n");

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        let result =
            load_fixture_into_store("badgen", "data", None, dir, dir, &mut store, &mut rng);
        assert!(
            result.is_err(),
            "an unknown generator name SHALL propagate as a load error"
        );
        // Lock in WHICH branch fired: the unknown-generator arm, not a parse failure.
        let err_msg = format!("{}", result.expect_err("should be an error"));
        assert!(
            err_msg.contains("unknown generator"),
            "error SHALL come from the unknown-generator branch, got: {err_msg}"
        );
        // Nothing SHALL be stored when generation fails.
        assert!(
            store.resolve("data").is_err(),
            "no namespace SHALL be stored when generation fails"
        );
    }

    // ---------------------------------------------------------------
    // 15. Distinct generated keys advance the rng (independent values
    //     within a single load call)
    // ---------------------------------------------------------------
    #[test]
    fn distinct_generated_keys_advance_rng() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();
        write_fixture(
            dir,
            "multi",
            "[vars]\na = \"${fake:email}\"\nb = \"${fake:email}\"\n",
        );

        let mut store = VariableStore::new();
        let mut rng = seeded_rng();

        load_fixture_into_store("multi", "user", None, dir, dir, &mut store, &mut rng)
            .expect("should load fixture");

        let user = store.resolve("user").expect("user should exist");
        let a = user
            .get_path("a")
            .and_then(|v| v.as_str())
            .expect("a should be a string");
        let b = user
            .get_path("b")
            .and_then(|v| v.as_str())
            .expect("b should be a string");
        assert_ne!(
            a, b,
            "two generators in one fixture SHALL draw from the advancing rng, not repeat"
        );
    }

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, content).expect("write");
    }

    fn load(root: &Path, fixture: &str, secret: Option<&str>) -> Result<VariableStore> {
        let secret: Option<toml::Value> = secret.map(|s| {
            toml::from_str::<toml::Table>(&format!("v = {s}")).expect("secret")["v"].clone()
        });
        let mut store = VariableStore::new();
        load_fixture_into_store(
            fixture,
            "t",
            secret.as_ref(),
            root,
            root,
            &mut store,
            &mut seeded_rng(),
        )?;
        Ok(store)
    }

    fn text(store: &VariableStore, path: &str) -> String {
        store
            .resolve("t")
            .expect("t")
            .get_path(path)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("t.{path} SHALL be a string"))
    }

    #[test]
    fn a_project_json_file_loads_whole_with_nested_keys_lists_and_scalars() {
        let tmp = TempDir::new().expect("tmp");
        write(
            tmp.path(),
            "src/locale/ja.json",
            r#"{"auth": {"signupCta": "登録"}, "steps": ["one", "two"], "n": 3, "ok": true, "none": null}"#,
        );
        let store = load(tmp.path(), "/src/locale/ja.json", None).expect("load");
        assert_eq!(text(&store, "auth.signupCta"), "登録");
        assert_eq!(text(&store, "steps.1"), "two");
        assert_eq!(text(&store, "n"), "3");
        assert_eq!(text(&store, "ok"), "true");
        assert_eq!(text(&store, "none"), "");
        assert_eq!(
            store.source_of("t"),
            Some(Path::new("src/locale/ja.json")),
            "the store SHALL remember the file, for error messages"
        );
    }

    #[test]
    fn a_project_toml_file_is_plain_data_without_vars_or_generators() {
        let tmp = TempDir::new().expect("tmp");
        write(
            tmp.path(),
            "config/app.toml",
            "secret = \"not golem's list\"\nemail = \"${fake:email}\"\n[api]\nport = 8080\n",
        );
        let store = load(tmp.path(), "/config/app.toml", None).expect("load");
        assert_eq!(text(&store, "secret"), "not golem's list");
        assert_eq!(text(&store, "email"), "${fake:email}");
        assert_eq!(text(&store, "api.port"), "8080");
    }

    #[test]
    fn a_project_file_that_does_not_parse_fails() {
        let tmp = TempDir::new().expect("tmp");
        write(tmp.path(), "bad.json", "{ nope");
        assert!(load(tmp.path(), "/bad.json", None).is_err());
    }

    #[test]
    fn step_secret_true_masks_every_value() {
        let tmp = TempDir::new().expect("tmp");
        write(
            tmp.path(),
            "c.json",
            r#"{"api": {"token": "tok-1111"}, "user": "u-2222"}"#,
        );
        load(tmp.path(), "/c.json", Some("true")).expect("load");
        assert_eq!(
            golem_common::secrets::mask("tok-1111 u-2222"),
            "${t.api.token} ${t.user}"
        );
    }

    #[test]
    fn step_secret_paths_mask_only_those_and_a_table_path_masks_under_it() {
        let tmp = TempDir::new().expect("tmp");
        write(
            tmp.path(),
            "c.json",
            r#"{"api": {"token": "tok-3333", "refresh": "ref-4444"}, "pw": "pw-5555", "user": "u-6666"}"#,
        );
        load(tmp.path(), "/c.json", Some(r#"["api", "pw"]"#)).expect("load");
        assert_eq!(
            golem_common::secrets::mask("tok-3333 ref-4444 pw-5555 u-6666"),
            "${t.api.token} ${t.api.refresh} ${t.pw} u-6666"
        );
    }

    #[test]
    fn step_secret_adds_to_the_fixture_list_and_false_changes_nothing() {
        let tmp = TempDir::new().expect("tmp");
        write_fixture(
            tmp.path(),
            "qa",
            "secret = [\"password\"]\n[vars]\npassword = \"pw-7777\"\npin = \"pin-8888\"\nuser = \"u-9999\"\n",
        );
        load(tmp.path(), "qa", Some("false")).expect("load");
        assert_eq!(
            golem_common::secrets::mask("pw-7777 pin-8888"),
            "${t.password} pin-8888",
            "secret = false SHALL keep the fixture's own list"
        );
        load(tmp.path(), "qa", Some(r#"["pin"]"#)).expect("load");
        assert_eq!(
            golem_common::secrets::mask("pw-7777 pin-8888 u-9999"),
            "${t.password} ${t.pin} u-9999"
        );
    }

    #[test]
    fn a_step_secret_path_the_file_lacks_fails_and_names_the_file() {
        let tmp = TempDir::new().expect("tmp");
        write(tmp.path(), "c.json", r#"{"token": "tok-0000"}"#);
        let err = load(tmp.path(), "/c.json", Some(r#"["tokn"]"#)).expect_err("typo");
        let msg = format!("{err:#}");
        assert!(msg.contains("\"tokn\"") && msg.contains("c.json"), "{msg}");
        assert_eq!(
            golem_common::secrets::mask("tok-0000"),
            "tok-0000",
            "a failed load SHALL register nothing"
        );

        write_fixture(tmp.path(), "qa", "[vars]\nuser = \"u\"\n");
        let err = load(tmp.path(), "qa", Some(r#"["pass"]"#)).expect_err("typo");
        assert!(
            format!("{err:#}").contains("__fixtures__/qa.toml"),
            "{err:#}"
        );
    }

    #[test]
    fn a_later_write_to_the_name_forgets_the_file() {
        let tmp = TempDir::new().expect("tmp");
        write(tmp.path(), "c.json", "{}");
        let mut store = load(tmp.path(), "/c.json", None).expect("load");
        store.set_in_scope(ScopeLevel::Flow, "t", VarValue::string("x"));
        assert_eq!(store.source_of("t"), None);
    }
}
