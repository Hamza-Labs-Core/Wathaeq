// SPDX-License-Identifier: MPL-2.0
//! Where Wathaeq keeps what is its own. Language, theme and dark page are shared by all Maktab
//! apps, so the Kit keeps those elsewhere.
use std::ffi::OsString;
use std::path::PathBuf;

/// The folder for the files of this app. "Delete my data" in the Windows uninstaller deletes it
/// all, so keep nothing outside it, and no document
/// in it but the copies of unsaved changes.
pub fn data_folder() -> Option<PathBuf> {
    data_folder_in(|name| std::env::var_os(name))
}

fn data_folder_in(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library").join("Application Support")
    } else {
        var("XDG_DATA_HOME").or_else(|| Some(var("HOME")?.join(".local").join("share")))?
    };
    Some(base.join("Wathaeq"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_data_is_in_the_folder_that_delete_my_data_removes() {
        let home = std::env::temp_dir();
        let (name, inside) = if cfg!(windows) {
            ("LOCALAPPDATA", "Wathaeq")
        } else if cfg!(target_os = "macos") {
            ("HOME", "Library/Application Support/Wathaeq")
        } else {
            ("HOME", ".local/share/Wathaeq")
        };
        let only = |var: &str| (var == name).then(|| home.clone().into_os_string());
        assert_eq!(data_folder_in(only), Some(home.join(inside)));
        assert_eq!(data_folder_in(|_| Some("not/absolute".into())), None);
        assert_eq!(data_folder_in(|_| None), None);
    }
}
