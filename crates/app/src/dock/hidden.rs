//! Per-user Deck-only exclusions. Pins and custom icons are never modified.
use nacre_core::dock::items::{key_of, Pin};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static HIDDEN: OnceLock<Mutex<Vec<Pin>>> = OnceLock::new();

fn path() -> PathBuf { crate::paths::config_dir().join("hidden_apps.txt") }

fn state() -> &'static Mutex<Vec<Pin>> {
    HIDDEN.get_or_init(|| {
        let apps = std::fs::read_to_string(path()).unwrap_or_default()
            .lines().filter_map(|line| {
                let (p, n) = line.split_once('\t')?;
                if p.trim().is_empty() { return None; }
                Some(Pin { path: p.to_string(), name: n.to_string() })
            }).collect();
        Mutex::new(apps)
    })
}

pub fn hidden_apps() -> Vec<Pin> {
    state().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn contains(apps: &[Pin], key: &str) -> bool {
    apps.iter().any(|p| key_of(&p.path) == key)
}

fn change(f: impl FnOnce(&mut Vec<Pin>)) -> bool {
    {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        f(&mut next);
        if next == *guard { return false; }
        if let Err(e) = super::pins::save(&path(), &next) {
            nacre_platform::log::line("hidden_apps", &format!("save failed: {e}"));
            return false;
        }
        *guard = next;
    }
    crate::prefs::broadcast();
    true
}

pub fn hide_app(path: &str, name: &str) -> bool {
    let k = key_of(path);
    if k.is_empty() || path.contains(['\n', '\r', '\t']) { return false; }
    change(|apps| {
        if !contains(apps, &k) {
            apps.push(Pin { path: path.to_string(), name: name.replace(['\n','\r','\t'], " ") });
        }
    })
}

pub fn restore_hidden_app(index: usize) {
    change(|apps| { if index < apps.len() { apps.remove(index); } });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_app_across_versioned_paths() {
        let apps = vec![Pin { path: r"C:\Apps\app-1.0.0\utility.exe".into(), name: "Utility".into() }];
        assert!(contains(&apps, &key_of(r"c:\apps\app-2.0.0\utility.exe")));
        assert!(!contains(&apps, &key_of(r"c:\apps\app-2.0.0\other.exe")));
    }
}
