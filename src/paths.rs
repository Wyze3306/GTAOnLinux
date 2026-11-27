use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

pub struct Paths {
    pub game: PathBuf,
    pub runtime: PathBuf,
    pub state: PathBuf,
    pub cache: PathBuf,
    pub storage_start: Option<PathBuf>,
    pub vulkan_icd: Option<PathBuf>,
    pub wine_root: Option<PathBuf>,
    pub native_shader_profile: Option<PathBuf>,
    pub local_game_cache: Option<PathBuf>,
}

fn xdg(variable: &str, fallback: &str) -> Result<PathBuf, String> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(fallback)))
        .ok_or_else(|| format!("Set {variable} or HOME to an absolute directory."))
}

impl Paths {
    pub fn load() -> Result<Self, String> {
        let config = match env::var_os("GTAONLINUX_CONFIG") {
            Some(path) => PathBuf::from(path),
            None => xdg("XDG_CONFIG_HOME", ".config")?.join("gtaonlinux/paths.conf"),
        };
        let text = fs::read_to_string(&config)
            .map_err(|e| format!("Cannot read {}: {e}", config.display()))?;
        let mut values = BTreeMap::new();
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let error = || {
                format!(
                    "Invalid path setting (unknown, duplicate or relative) at {}:{}.",
                    config.display(),
                    i + 1
                )
            };
            let (key, path) = line.split_once('=').ok_or_else(error)?;
            let key = key.trim();
            let path = PathBuf::from(path.trim());
            if !matches!(
                key,
                "game"
                    | "runtime"
                    | "state"
                    | "cache"
                    | "storage_start"
                    | "vulkan_icd"
                    | "wine_root"
                    | "native_shader_profile"
                    | "local_game_cache"
            ) || !path.is_absolute()
                || values.insert(key, path).is_some()
            {
                return Err(error());
            }
        }
        let mut required = |key| {
            values
                .remove(key)
                .ok_or_else(|| format!("Missing {key} in {}.", config.display()))
        };
        let game = required("game")?;
        let runtime = required("runtime")?;
        let state = values
            .remove("state")
            .unwrap_or(xdg("XDG_DATA_HOME", ".local/share")?.join("gtaonlinux/state"));
        let cache = values
            .remove("cache")
            .unwrap_or(xdg("XDG_CACHE_HOME", ".cache")?.join("gtaonlinux"));
        Ok(Paths {
            game,
            runtime,
            state,
            cache,
            storage_start: values.remove("storage_start"),
            vulkan_icd: values.remove("vulkan_icd"),
            wine_root: values.remove("wine_root"),
            native_shader_profile: values.remove("native_shader_profile"),
            local_game_cache: values.remove("local_game_cache"),
        })
    }
}

pub fn make_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("Cannot create {}: {e}", path.display()))
}
