// Copyright (c) 2026 Casual Office
// SPDX-License-Identifier: Apache-2.0

//! macOS: print a PDF file through PDFKit + the standard `NSPrintOperation`
//! print panel (printer, copies, page range, and a live preview).

use objc2::AnyThread;
use objc2::MainThreadMarker;
use objc2_app_kit::NSPrintInfo;
use objc2_foundation::{NSString, NSURL};
use objc2_pdf_kit::{PDFDocument, PDFPrintScalingMode};
use std::path::Path;

/// Show the print panel for the PDF at `path`. Must run on the main thread.
/// Returns `Ok(true)` when the user printed, `Ok(false)` when they cancelled,
/// and `Err` when PDFKit couldn't open or print the file (the caller then
/// falls back to opening it in the default viewer).
pub fn print_pdf_file(path: &Path, title: &str) -> Result<bool, String> {
    let mtm = MainThreadMarker::new().ok_or("print must run on the main thread")?;
    let path_str = path.to_str().ok_or("print file path isn't valid UTF-8")?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
    let doc = unsafe { PDFDocument::initWithURL(PDFDocument::alloc(), &url) }
        .ok_or("PDFKit couldn't open the PDF")?;
    let info = NSPrintInfo::sharedPrintInfo();
    let op = unsafe {
        doc.printOperationForPrintInfo_scalingMode_autoRotate(
            Some(&info),
            PDFPrintScalingMode::PageScaleDownToFit,
            true,
            mtm,
        )
    }
    .ok_or("PDFKit couldn't create a print operation")?;
    op.setShowsPrintPanel(true);
    op.setShowsProgressPanel(true);
    op.setJobTitle(Some(&NSString::from_str(title)));
    // Modal print panel; returns once the user prints or cancels.
    Ok(op.runOperation())
}
