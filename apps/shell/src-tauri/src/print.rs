// Copyright (c) 2026 Casual Office
// SPDX-License-Identifier: Apache-2.0

//! Native PDF printing for the PDF editor (`print_pdf`).
//!
//! The PDF editor builds a print-ready PDF in the webview (page range, scale,
//! annotations baked) and hands its bytes to this command, which writes them to
//! a private temp file and opens the operating system's print flow for it:
//!
//! - **Linux**: the GTK print dialog (`GtkPrintUnixDialog`, part of libgtk-3,
//!   already linked through WebKitGTK). The chosen printer receives the PDF file
//!   itself via `GtkPrintJob` — CUPS rasterises it, so no PDF renderer is
//!   needed here (poppler is GPL and stays out of the app).
//! - **macOS**: PDFKit's `PDFDocument` print operation → the standard
//!   `NSPrintOperation` print panel (with its preview).
//! - **Windows**: the shell `print` verb on the file (`ShellExecuteW`), which
//!   asks the default PDF app to print it.
//!
//! When the native path is unavailable (no PDF print handler, PDFKit can't open
//! the file, no GTK window) the file is opened in the default PDF viewer and
//! the result says `method: "opened-viewer"` so the editor can tell the user to
//! print from there. Hard failures are returned as `Err(message)` so the
//! editor's print dialog can show them.
//!
//! Temp files live in `<tmp>/casualoffice-print/`. A file is deleted as soon as
//! the print job has consumed it where we can know that (Linux, macOS); files
//! handed to another app (Windows print verb, viewer fallback) are kept until
//! they are older than [`STALE_AFTER`] and are swept on the next print.

use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "macos")]
#[path = "print/macos.rs"]
mod mac;
#[cfg(target_os = "windows")]
#[path = "print/windows.rs"]
mod win;

/// Structured result of [`print_pdf`], serialised to the webview as
/// `{ ok, method, message? }`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PrintResult {
    /// The print flow ran (including the user cancelling the dialog).
    pub ok: bool,
    /// How the document was printed: `gtk-print-dialog`, `macos-print-panel`,
    /// `shell-print-verb`, `opened-viewer`, or `cancelled`.
    pub method: String,
    /// Something the editor should tell the user (e.g. "print from your PDF
    /// viewer"), when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl PrintResult {
    fn ok(method: &str) -> Self {
        Self {
            ok: true,
            method: method.to_string(),
            message: None,
        }
    }
    #[allow(dead_code)] // unused on targets whose native path always prints
    fn opened_viewer() -> Self {
        Self {
            ok: true,
            method: "opened-viewer".to_string(),
            message: Some(
                "The document opened in your PDF viewer — print it from there.".to_string(),
            ),
        }
    }
}

/// Folder (under the OS temp dir) holding print temp files.
const PRINT_DIR_NAME: &str = "casualoffice-print";
/// Temp files handed to another app are swept once they are this old.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

static PRINT_SEQ: AtomicU64 = AtomicU64::new(0);

fn print_dir() -> PathBuf {
    std::env::temp_dir().join(PRINT_DIR_NAME)
}

/// True when `bytes` carry a PDF header (`%PDF-` within the first 1 KiB, the
/// tolerance PDF readers allow). Guards against writing — and then asking the
/// OS shell to "print" — anything that isn't a PDF.
pub(crate) fn looks_like_pdf(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    head.windows(5).any(|w| w == b"%PDF-")
}

fn is_print_temp_name(name: &str) -> bool {
    name.starts_with("print-") && name.ends_with(".pdf")
}

/// Write `bytes` to a new, uniquely named `.pdf` file in `dir` (created if
/// missing). The file is created exclusively (never overwrites) and, on Unix,
/// readable only by the current user.
pub(crate) fn write_print_temp(dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    if bytes.is_empty() {
        return Err("There's nothing to print — the document is empty.".to_string());
    }
    if !looks_like_pdf(bytes) {
        return Err("The print data isn't a PDF.".to_string());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create print folder: {e}"))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PRINT_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("print-{}-{nanos}-{seq}.pdf", std::process::id()));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("create print file: {e}"))?;
    let written = file.write_all(bytes).and_then(|_| file.sync_all());
    if let Err(e) = written {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(format!("write print file: {e}"));
    }
    Ok(path)
}

/// Delete print temp files in `dir` last modified more than `max_age` ago.
/// Best-effort (a file still locked by another app is skipped); returns how
/// many were removed. Only touches files named like ours.
pub(crate) fn prune_stale(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_print_temp_name(&name.to_string_lossy()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= max_age);
        if old && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Removes the temp file when dropped — for flows where we know when the print
/// system is done with it.
pub(crate) struct TempFile(pub(crate) PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Open `path` in the default PDF viewer (xdg-open / open / ShellExecute).
#[allow(dead_code)] // reachable only from some platform branches
fn open_in_viewer(path: &Path) -> Result<PrintResult, String> {
    tauri_plugin_opener::open_path(path, None::<&str>)
        .map(|_| PrintResult::opened_viewer())
        .map_err(|e| format!("Couldn't open the PDF for printing: {e}"))
}

/// Print a PDF through the operating system. `bytes` is the PDF file (the
/// editor's bridge sends it as a JSON number array, like `write_recovery`);
/// `title` names the print job.
#[tauri::command]
pub async fn print_pdf(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    bytes: Vec<u8>,
    title: Option<String>,
) -> Result<PrintResult, String> {
    let dir = print_dir();
    prune_stale(&dir, STALE_AFTER);
    let path = write_print_temp(&dir, &bytes)?;
    drop(bytes);
    let title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "Casual PDF document".to_string());
    platform_print(app, window, path, title).await
}

/// Run `f` on the main (UI) thread and wait for its result without blocking an
/// async worker. Native print dialogs must be driven from the UI thread.
async fn on_main_thread<T, F>(app: &tauri::AppHandle, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel::<T>();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| format!("couldn't reach the UI thread: {e}"))?;
    tauri::async_runtime::spawn_blocking(move || rx.recv())
        .await
        .map_err(|e| format!("print task failed: {e}"))?
        .map_err(|_| "the print dialog closed without a result".to_string())
}

#[cfg(target_os = "linux")]
async fn platform_print(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    path: PathBuf,
    title: String,
) -> Result<PrintResult, String> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<PrintResult, String>>();
    let path_for_dialog = path.clone();
    let started = on_main_thread(&app, move || {
        let parent = window.gtk_window().ok();
        linux::run_print_dialog(parent, path_for_dialog, &title, tx)
    })
    .await?;
    match started {
        // The dialog is unavailable (e.g. no GTK window) → default viewer.
        Err(linux::Unavailable) => open_in_viewer(&path),
        // Dialog ran; the job (or a cancel) reports through the channel.
        Ok(()) => tauri::async_runtime::spawn_blocking(move || rx.recv())
            .await
            .map_err(|e| format!("print task failed: {e}"))?
            .map_err(|_| "the print job ended without a result".to_string())?,
    }
}

#[cfg(target_os = "macos")]
async fn platform_print(
    app: tauri::AppHandle,
    _window: tauri::WebviewWindow,
    path: PathBuf,
    title: String,
) -> Result<PrintResult, String> {
    let file = TempFile(path.clone());
    let outcome = on_main_thread(&app, move || mac::print_pdf_file(&path, &title)).await?;
    match outcome {
        Ok(true) => Ok(PrintResult::ok("macos-print-panel")),
        Ok(false) => Ok(PrintResult::ok("cancelled")),
        // PDFKit couldn't open/print the file → let Preview (or the default
        // viewer) handle it; keep the file for the viewer (swept later).
        Err(_) => {
            let path = file.0.clone();
            std::mem::forget(file);
            open_in_viewer(&path)
        }
    }
}

#[cfg(target_os = "windows")]
async fn platform_print(
    app: tauri::AppHandle,
    _window: tauri::WebviewWindow,
    path: PathBuf,
    _title: String,
) -> Result<PrintResult, String> {
    // ShellExecute belongs on an STA thread with a message loop: the UI thread.
    let outcome = on_main_thread(&app, move || win::shell_print(&path)).await?;
    match outcome? {
        win::ShellPrint::Printed => Ok(PrintResult {
            ok: true,
            method: "shell-print-verb".to_string(),
            message: Some("Sent to your PDF app to print.".to_string()),
        }),
        win::ShellPrint::OpenedViewer => Ok(PrintResult::opened_viewer()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
async fn platform_print(
    _app: tauri::AppHandle,
    _window: tauri::WebviewWindow,
    path: PathBuf,
    _title: String,
) -> Result<PrintResult, String> {
    open_in_viewer(&path)
}

/// Linux: GTK's own print dialog + a `GtkPrintJob` that sends the PDF file to
/// the chosen printer. The `gtkunixprint` API lives in libgtk-3 but isn't bound
/// by the gtk-rs 0.18 crates, so the handful of calls are declared here.
#[cfg(target_os = "linux")]
mod linux {
    use super::{PrintResult, TempFile};
    use gtk::glib::translate::{from_glib_none, ToGlibPtr};
    use gtk::prelude::*;
    use std::ffi::{c_char, c_uint, CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    mod ffi {
        use gtk::ffi::{GtkPageSetup, GtkPrintSettings, GtkWidget, GtkWindow};
        use gtk::glib::ffi::{gboolean, gpointer, GDestroyNotify, GError};
        use std::ffi::{c_char, c_uint};

        #[repr(C)]
        pub struct GtkPrinter {
            _private: [u8; 0],
        }
        #[repr(C)]
        pub struct GtkPrintJob {
            _private: [u8; 0],
        }
        pub type GtkPrintJobCompleteFunc =
            Option<unsafe extern "C" fn(*mut GtkPrintJob, gpointer, *const GError)>;

        #[link(name = "gtk-3")]
        extern "C" {
            pub fn gtk_print_unix_dialog_new(
                title: *const c_char,
                parent: *mut GtkWindow,
            ) -> *mut GtkWidget;
            pub fn gtk_print_unix_dialog_set_manual_capabilities(
                dialog: *mut GtkWidget,
                capabilities: c_uint,
            );
            pub fn gtk_print_unix_dialog_get_selected_printer(
                dialog: *mut GtkWidget,
            ) -> *mut GtkPrinter;
            pub fn gtk_print_unix_dialog_get_settings(
                dialog: *mut GtkWidget,
            ) -> *mut GtkPrintSettings;
            pub fn gtk_print_unix_dialog_get_page_setup(
                dialog: *mut GtkWidget,
            ) -> *mut GtkPageSetup;
            pub fn gtk_printer_accepts_pdf(printer: *mut GtkPrinter) -> gboolean;
            pub fn gtk_print_job_new(
                title: *const c_char,
                printer: *mut GtkPrinter,
                settings: *mut GtkPrintSettings,
                page_setup: *mut GtkPageSetup,
            ) -> *mut GtkPrintJob;
            pub fn gtk_print_job_set_source_file(
                job: *mut GtkPrintJob,
                filename: *const c_char,
                error: *mut *mut GError,
            ) -> gboolean;
            pub fn gtk_print_job_send(
                job: *mut GtkPrintJob,
                callback: GtkPrintJobCompleteFunc,
                user_data: gpointer,
                dnotify: GDestroyNotify,
            );
        }
    }

    /// The GTK dialog couldn't be shown (fall back to the default viewer).
    pub struct Unavailable;

    /// State owned by an in-flight print job: the result channel and the temp
    /// file, deleted once GTK has finished spooling it.
    struct JobData {
        tx: Sender<Result<PrintResult, String>>,
        _file: TempFile,
    }

    unsafe extern "C" fn job_complete(
        _job: *mut ffi::GtkPrintJob,
        user_data: gtk::glib::ffi::gpointer,
        error: *const gtk::glib::ffi::GError,
    ) {
        let data = &*(user_data as *const JobData);
        let result = if error.is_null() {
            Ok(PrintResult::ok("gtk-print-dialog"))
        } else {
            let msg = CStr::from_ptr((*error).message).to_string_lossy();
            Err(format!("Printing failed: {msg}"))
        };
        let _ = data.tx.send(result);
    }

    unsafe extern "C" fn job_data_free(user_data: gtk::glib::ffi::gpointer) {
        drop(Box::from_raw(user_data as *mut JobData));
    }

    /// Show the print dialog (modal, on the GTK main thread) and, when the user
    /// confirms, submit the PDF file to the chosen printer. The outcome is sent
    /// on `tx` — immediately for cancel/errors, or from GTK's job-complete
    /// callback once the file is spooled.
    pub fn run_print_dialog(
        parent: Option<gtk::ApplicationWindow>,
        path: PathBuf,
        title: &str,
        tx: Sender<Result<PrintResult, String>>,
    ) -> Result<(), Unavailable> {
        let file = TempFile(path);
        let c_title = CString::new(title.replace('\0', "")).unwrap_or_default();
        let c_dialog_title = CString::new("Print").unwrap_or_default();
        let c_path = match CString::new(file.0.as_os_str().as_bytes()) {
            Ok(p) => p,
            Err(_) => {
                std::mem::forget(file); // keep it for the viewer fallback
                return Err(Unavailable);
            }
        };
        let parent_ptr: *mut gtk::ffi::GtkWindow = parent
            .as_ref()
            .map(|w| w.upcast_ref::<gtk::Window>().to_glib_none().0)
            .unwrap_or(std::ptr::null_mut());

        unsafe {
            let widget = ffi::gtk_print_unix_dialog_new(c_dialog_title.as_ptr(), parent_ptr);
            if widget.is_null() {
                std::mem::forget(file); // keep it for the viewer fallback
                return Err(Unavailable);
            }
            // 0 = the app does none of the work itself: page ranges, copies,
            // collation, scaling, etc. are offered when the print system (CUPS)
            // can apply them to the PDF it receives.
            ffi::gtk_print_unix_dialog_set_manual_capabilities(widget, 0 as c_uint);
            let dialog: gtk::Dialog = from_glib_none(widget as *mut gtk::ffi::GtkDialog);
            let response = dialog.run();

            if response != gtk::ResponseType::Ok {
                dialog.destroy();
                let _ = tx.send(Ok(PrintResult::ok("cancelled")));
                return Ok(());
            }

            let printer = ffi::gtk_print_unix_dialog_get_selected_printer(widget);
            if printer.is_null() {
                dialog.destroy();
                let _ = tx.send(Err("No printer was selected.".to_string()));
                return Ok(());
            }
            if ffi::gtk_printer_accepts_pdf(printer) == 0 {
                dialog.destroy();
                let _ = tx.send(Err(
                    "That printer can't take PDF files directly. Choose another printer, or save a print-ready PDF and print it from your PDF viewer."
                        .to_string(),
                ));
                return Ok(());
            }
            let settings = ffi::gtk_print_unix_dialog_get_settings(widget); // transfer full
            let page_setup = ffi::gtk_print_unix_dialog_get_page_setup(widget); // transfer none
            let job = ffi::gtk_print_job_new(
                c_title.as_ptr() as *const c_char,
                printer,
                settings,
                page_setup,
            );
            if !settings.is_null() {
                gtk::glib::gobject_ffi::g_object_unref(settings as *mut _);
            }
            // The job holds its own refs to the printer/settings/page setup.
            dialog.destroy();
            if job.is_null() {
                let _ = tx.send(Err("Couldn't create the print job.".to_string()));
                return Ok(());
            }

            let mut err: *mut gtk::glib::ffi::GError = std::ptr::null_mut();
            if ffi::gtk_print_job_set_source_file(job, c_path.as_ptr(), &mut err) == 0 {
                let msg = if err.is_null() {
                    "unknown error".to_string()
                } else {
                    let m = CStr::from_ptr((*err).message)
                        .to_string_lossy()
                        .into_owned();
                    gtk::glib::ffi::g_error_free(err);
                    m
                };
                gtk::glib::gobject_ffi::g_object_unref(job as *mut _);
                let _ = tx.send(Err(format!("Couldn't read the PDF for printing: {msg}")));
                return Ok(());
            }

            let data = Box::into_raw(Box::new(JobData { tx, _file: file }));
            ffi::gtk_print_job_send(
                job,
                Some(job_complete),
                data as gtk::glib::ffi::gpointer,
                Some(job_data_free),
            );
            // The print backend keeps its own reference for the duration of the
            // send; drop ours.
            gtk::glib::gobject_ffi::g_object_unref(job as *mut _);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PDF: &[u8] = b"%PDF-1.7\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n";

    /// Unique scratch dir per test, removed on drop.
    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            let n = PRINT_SEQ.fetch_add(1, Ordering::Relaxed);
            let d = std::env::temp_dir().join(format!(
                "casualoffice-print-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            Dir(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn writes_exact_bytes_to_a_unique_pdf_file() {
        let dir = Dir::new("write");
        let a = write_print_temp(&dir.0, PDF).unwrap();
        let b = write_print_temp(&dir.0, PDF).unwrap();
        assert_ne!(a, b, "each print gets its own file");
        assert_eq!(std::fs::read(&a).unwrap(), PDF);
        assert_eq!(a.extension().unwrap(), "pdf");
        assert!(is_print_temp_name(
            &a.file_name().unwrap().to_string_lossy()
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "print file is private to the user");
        }
    }

    #[test]
    fn rejects_empty_and_non_pdf_bytes() {
        let dir = Dir::new("reject");
        assert!(write_print_temp(&dir.0, b"").is_err());
        assert!(write_print_temp(&dir.0, b"MZ\x90\x00 not a pdf").is_err());
        // Nothing was written.
        let n = std::fs::read_dir(&dir.0).map(|r| r.count()).unwrap_or(0);
        assert_eq!(n, 0);
        // A header after a little leading junk is still a PDF.
        assert!(looks_like_pdf(b"\xEF\xBB\xBF%PDF-1.4\n"));
    }

    #[test]
    fn temp_file_guard_deletes_on_drop() {
        let dir = Dir::new("guard");
        let p = write_print_temp(&dir.0, PDF).unwrap();
        {
            let _g = TempFile(p.clone());
            assert!(p.exists());
        }
        assert!(!p.exists());
    }

    #[test]
    fn prune_removes_only_stale_print_files() {
        let dir = Dir::new("prune");
        let ours = write_print_temp(&dir.0, PDF).unwrap();
        let other = dir.0.join("keep-me.pdf");
        std::fs::write(&other, PDF).unwrap();

        // Fresh files survive a normal sweep.
        assert_eq!(prune_stale(&dir.0, STALE_AFTER), 0);
        assert!(ours.exists());

        // With a zero max age our file is stale; the foreign file is untouched.
        assert_eq!(prune_stale(&dir.0, Duration::ZERO), 1);
        assert!(!ours.exists());
        assert!(other.exists());

        // A missing folder is fine.
        assert_eq!(prune_stale(&dir.0.join("nope"), Duration::ZERO), 0);
    }

    #[test]
    fn result_serialises_to_the_bridge_contract() {
        let v = serde_json::to_value(PrintResult::ok("gtk-print-dialog")).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "ok": true, "method": "gtk-print-dialog" })
        );
        let v = serde_json::to_value(PrintResult::opened_viewer()).unwrap();
        assert_eq!(v["method"], "opened-viewer");
        assert!(v["message"].is_string());
    }
}
