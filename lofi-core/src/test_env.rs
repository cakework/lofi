/// Hold the lock for the affected variables until this guard drops.
pub(crate) fn capture_env(key: &'static str) -> EnvRestore {
    EnvRestore {
        key,
        prev: std::env::var_os(key),
    }
}

pub(crate) struct EnvRestore {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}
