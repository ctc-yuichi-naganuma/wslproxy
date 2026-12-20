use super::file::FileConfig;

pub(super) fn file_with(toml_str: &str) -> FileConfig {
    toml::from_str(toml_str).unwrap()
}
