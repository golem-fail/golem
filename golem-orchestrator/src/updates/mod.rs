//! Serve a run's JavaScript to the app as an update, so a cached build runs
//! the checkout's JS (`updates = "expo"` on an app in golem.toml).

pub mod check;
pub mod expo;
pub mod server;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use golem_parser::ProjectAppConfig;

pub use server::{UpdatesLease, UpdatesServers};

/// The environment variable that tells an install script where to export
/// the app's JS.
pub const DIR_ENV: &str = "GOLEM_UPDATES_DIR";

/// Where one app's update comes from and which port its build asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppUpdates {
    pub port: u16,
    /// Holds one folder per platform, written by the install script.
    pub dir: PathBuf,
}

impl AppUpdates {
    /// Whether the install script has exported for `platform`. The install
    /// cache cannot say: a build installed before `updates` was set, or an
    /// export folder deleted since, leaves nothing to serve.
    pub fn has_export(&self, platform: &str) -> bool {
        self.dir.join(platform).join("metadata.json").is_file()
    }
}

/// The apps that take updates, by name, under the run's `--profile`. Each
/// profile has its own folder, so two runs of one project on different
/// profiles do not overwrite each other's export.
pub fn plan(
    project_apps: &[ProjectAppConfig],
    project_root: &Path,
    profile: Option<&str>,
) -> HashMap<String, AppUpdates> {
    let mut plan = HashMap::new();
    for app in project_apps {
        if plan.contains_key(&app.name) {
            continue;
        }
        let entry = profile
            .and_then(|p| {
                project_apps
                    .iter()
                    .find(|a| a.name == app.name && a.profile.as_deref() == Some(p))
            })
            .or_else(|| {
                project_apps
                    .iter()
                    .find(|a| a.name == app.name && a.profile.is_none())
            });
        let Some(entry) = entry else { continue };
        let (Some(_), Some(port)) = (entry.updates, entry.updates_port) else {
            continue;
        };
        let dir = project_root
            .join(".golem/updates")
            .join(&app.name)
            .join(entry.profile.as_deref().unwrap_or("default"));
        plan.insert(app.name.clone(), AppUpdates { port, dir });
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, profile: Option<&str>, port: Option<u16>) -> ProjectAppConfig {
        let toml = format!(
            "name = \"{name}\"\n{}{}",
            profile
                .map(|p| format!("profile = \"{p}\"\n"))
                .unwrap_or_default(),
            port.map(|p| format!("updates = \"expo\"\nupdates_port = {p}\n"))
                .unwrap_or_default(),
        );
        toml::from_str(&toml).expect("app")
    }

    #[test]
    fn only_apps_with_updates_are_planned_each_in_its_own_folder() {
        let apps = [app("a", None, Some(8090)), app("b", None, None)];
        let plan = plan(&apps, Path::new("/p"), None);
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan["a"],
            AppUpdates {
                port: 8090,
                dir: PathBuf::from("/p/.golem/updates/a/default"),
            }
        );
    }

    #[test]
    fn an_export_counts_once_its_metadata_is_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let updates = AppUpdates {
            port: 8090,
            dir: tmp.path().to_path_buf(),
        };
        assert!(!updates.has_export("ios"));
        std::fs::create_dir_all(tmp.path().join("ios")).expect("mkdir");
        assert!(!updates.has_export("ios"), "an empty folder is no export");
        std::fs::write(tmp.path().join("ios/metadata.json"), "{}").expect("write");
        assert!(updates.has_export("ios"));
        assert!(!updates.has_export("android"));
    }

    #[test]
    fn the_runs_profile_picks_the_entry_and_the_folder() {
        let apps = [app("a", None, None), app("a", Some("test"), Some(8090))];
        assert!(plan(&apps, Path::new("/p"), None).is_empty());
        let plan = plan(&apps, Path::new("/p"), Some("test"));
        assert_eq!(plan["a"].dir, PathBuf::from("/p/.golem/updates/a/test"));

        // A profile the app lacks falls back to its default entry.
        let apps = [app("a", None, Some(8090))];
        let fallback = super::plan(&apps, Path::new("/p"), Some("qa"));
        assert_eq!(
            fallback["a"].dir,
            PathBuf::from("/p/.golem/updates/a/default")
        );
    }
}
