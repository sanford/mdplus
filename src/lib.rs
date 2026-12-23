// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![doc = include_str!("../README.md")]

pub mod code;
#[cfg(feature = "diagrams")]
pub mod diagram;
mod doc;
#[cfg(feature = "folder")]
pub mod folder;
pub mod html;
pub mod links;
mod spans;

pub use comrak;
pub use doc::*;
pub use spans::{Span, SpanKind, spans};
