use std::ffi::OsString;
use std::sync::{Mutex, MutexGuard};

/// Global mutex shared across all test modules to prevent parallel tests from
/// interfering with each other when mutating environment variables.
/// Recovering from poisoning is safe: `EnvGuard::drop` restores the saved
/// environment variables during unwinding before releasing this unit mutex.
pub static ENV_MUTEX: Mutex<()> = Mutex::new(());

/// RAII guard that locks [`ENV_MUTEX`] and restores environment variables on drop.
pub struct EnvGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    vars: Vec<(OsString, Option<OsString>)>,
}

impl<'a> EnvGuard<'a> {
    pub fn new(var_names: &[&str]) -> Self {
        let lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let vars = var_names
            .iter()
            .map(|&name| (OsString::from(name), std::env::var_os(name)))
            .collect();
        Self { _lock: lock, vars }
    }

    /// Locks [`ENV_MUTEX`], snapshots every variable starting with `prefix`
    /// plus any names in `extra`, and removes all of them until drop.
    pub fn clear_prefix(prefix: &str, extra: &[&str]) -> Self {
        let lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<OsString> = std::env::vars_os()
            .map(|(name, _)| name)
            .filter(|name| name.as_encoded_bytes().starts_with(prefix.as_bytes()))
            .collect();
        for &name in extra {
            let os_name = OsString::from(name);
            if !names.iter().any(|existing| existing == &os_name) {
                names.push(os_name);
            }
        }
        let vars: Vec<(OsString, Option<OsString>)> = names
            .iter()
            .map(|name| (name.clone(), std::env::var_os(name)))
            .collect();
        for (name, _) in &vars {
            std::env::remove_var(name);
        }
        Self { _lock: lock, vars }
    }

    pub fn set(&self, name: &str, value: &str) {
        debug_assert!(
            self.vars.iter().any(|(n, _)| n == name),
            "EnvGuard::set called with unregistered var: {name}"
        );
        std::env::set_var(name, value);
    }

    pub fn remove(&self, name: &str) {
        debug_assert!(
            self.vars.iter().any(|(n, _)| n == name),
            "EnvGuard::remove called with unregistered var: {name}"
        );
        std::env::remove_var(name);
    }
}

impl Drop for EnvGuard<'_> {
    fn drop(&mut self) {
        for (name, value) in &self.vars {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}
