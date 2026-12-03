// Copyright (c) 2026 Casual Office
// SPDX-License-Identifier: Apache-2.0

//! Windows: print a PDF file with the shell `print` verb, i.e. the default PDF
//! app's registered print command. Falls back to opening the file in the
//! default PDF viewer when no app registers a print verb for `.pdf`.

use std::path::Path;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// `ShellExecute` result codes (<= 32 means failure).
const SE_ERR_NOASSOC: isize = 31;
const SE_ERR_ASSOCINCOMPLETE: isize = 27;
const ERROR_FILE_NOT_FOUND: isize = 2;

/// How the file was handed off.
pub enum ShellPrint {
    /// The default PDF app received the print command.
    Printed,
    /// No print verb — the file was opened in the default viewer instead.
    OpenedViewer,
}

fn shell_execute(verb: PCWSTR, file: &HSTRING) -> isize {
    unsafe {
        ShellExecuteW(
            None,
            verb,
            file,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    }
    .0 as isize
}

/// Ask Windows to print `path`. Call from the UI (STA) thread.
pub fn shell_print(path: &Path) -> Result<ShellPrint, String> {
    let file = HSTRING::from(path.as_os_str());
    let code = shell_execute(w!("print"), &file);
    if code > 32 {
        return Ok(ShellPrint::Printed);
    }
    if code == SE_ERR_NOASSOC || code == SE_ERR_ASSOCINCOMPLETE {
        // No app registers "print" for .pdf — try plain "open".
        let open = shell_execute(w!("open"), &file);
        if open > 32 {
            return Ok(ShellPrint::OpenedViewer);
        }
        return Err(
            "No app on this PC can print or open PDF files. Install a PDF reader, or save a print-ready PDF."
                .to_string(),
        );
    }
    if code == ERROR_FILE_NOT_FOUND {
        return Err("The print file went missing before printing started.".to_string());
    }
    Err(format!(
        "Windows couldn't start printing (ShellExecute error {code})."
    ))
}
