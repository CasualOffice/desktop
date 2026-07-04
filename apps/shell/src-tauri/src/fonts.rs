// Copyright (c) 2026 Casual Office
// SPDX-License-Identifier: Apache-2.0

//! Native system-font resolution for the PDF editor's text-editing feature.
//!
//! When a user edits text on the desktop, the editor prefers the *genuine*
//! installed font (e.g. real Calibri or Arial) over a bundled metric-compatible
//! substitute or a Google Font — the best possible fidelity. The web build can't
//! read installed fonts; the desktop shell can, via `fontdb`, and hands the face
//! bytes to the webview so pdf-lib embeds the real typeface.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use fontdb::{Database, Family, Query, Stretch, Style, Weight};

/// Resolve an installed system font by family + weight + italic and return its
/// face file as **base64** (base64, not `Vec<u8>` — large font files as a JSON
/// array hit the same tail-truncation the chunked document reader works around).
///
/// Returns `None` when no matching family is installed, or when the match is a
/// TrueType Collection (`ttcf`): pdf-lib can't embed one face out of a
/// collection, so the caller falls back to a bundled / Google Font.
#[tauri::command]
pub fn resolve_system_font(family: String, weight: u16, italic: bool) -> Option<String> {
    let mut db = Database::new();
    db.load_system_fonts();

    let query = Query {
        families: &[Family::Name(&family)],
        weight: Weight(weight),
        stretch: Stretch::Normal,
        style: if italic { Style::Italic } else { Style::Normal },
    };
    let id = db.query(&query)?;

    db.with_face_data(id, |data, _face_index| {
        // Skip TrueType Collections — a single face can't be pulled out for
        // pdf-lib embedding here; let the caller fall back.
        if data.len() >= 4 && &data[0..4] == b"ttcf" {
            return None;
        }
        Some(STANDARD.encode(data))
    })
    .flatten()
}
