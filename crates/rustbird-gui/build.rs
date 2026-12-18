// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Embed the application icon into the Windows executable (resource ID 1,
// which GPUI's Windows backend loads for the window class/taskbar icon and
// which Explorer/shortcuts use for the app icon).
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.rc");
    #[cfg(target_os = "windows")]
    {
        if std::env::var("TARGET").unwrap_or_default().contains("gnu") {
            let has_windres = std::env::var_os("PATH")
                .map(|p| {
                    std::env::split_paths(&p)
                        .any(|d| d.join("windres.exe").is_file())
                })
                .unwrap_or(false);
            if !has_windres {
                for dir in [r"C:\msys64\mingw64\bin", r"C:\msys64\ucrt64\bin"] {
                    if std::path::Path::new(dir).join("windres.exe").is_file() {
                        if let Some(old) = std::env::var_os("PATH") {
                            let mut dirs = vec![std::path::PathBuf::from(dir)];
                            dirs.extend(std::env::split_paths(&old));
                            if let Ok(joined) = std::env::join_paths(dirs) {
                                std::env::set_var("PATH", joined);
                            }
                        }
                        break;
                    }
                }
            }
        }
        embed_resource::compile("assets/icon.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}
