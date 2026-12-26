// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Embeds the application icon into the Windows executable (Explorer,
//! taskbar, Alt-Tab). Nothing to do on other platforms: macOS takes the
//! icon from the .app bundle, Linux from the .desktop entry.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // winresource is a build-dependency only on Windows hosts; release
    // builds for Windows run natively there (see .github/workflows).
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Bloodbird");
        res.set("FileDescription", "Bloodbird");
        res.compile().expect("embed Windows resources");
    }
}
