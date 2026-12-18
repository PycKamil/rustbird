// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Rustbird headless media services shared by the desktop frontends.
//!
//! These modules do not depend on GPUI: message HTML preparation,
//! explicit remote-image fetching, PDF preview/stamping and the saved
//! signature library live here once instead of being copied into both
//! `rustbird-gui` and `rustbird-design`.

pub mod html_view;
pub mod pdf;
pub mod remote_images;
pub mod signature;
