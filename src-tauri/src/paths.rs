//! App data root resolution.
//!
//! Portable mode: when a `myshell-data` directory exists beside the
//! executable, that directory is used instead of the OS config directory
//! (Windows `%APPDATA%\myshell`, Linux/macOS `~/.config/myshell`). Every
//! module that stores data resolves the root through this single function.

use std::path::PathBuf;

pub fn config_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("myshell-data");
            if portable.is_dir() {
                return Some(portable);
            }
        }
    }
    dirs::config_dir()
}
