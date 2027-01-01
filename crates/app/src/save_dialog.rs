//! Asks where to save a file, with the system's own dialog. The rest of the
//! program keeps running meanwhile, so STOP TX still works.

use std::path::PathBuf;

#[cfg(target_os = "macos")]
pub struct SaveDialog {
    panel: objc2::rc::Retained<objc2_app_kit::NSSavePanel>,
    answer: std::sync::mpsc::Receiver<Option<PathBuf>>,
}

#[cfg(target_os = "macos")]
impl SaveDialog {
    /// Offer to save under this name, which ends in `.extension`.
    pub fn open(title: &str, name: &str, extension: &str) -> Result<SaveDialog, String> {
        use objc2_app_kit::{NSModalResponseOK, NSSavePanel};
        use objc2_foundation::{MainThreadMarker, NSArray, NSString};

        let main = MainThreadMarker::new().ok_or("the save window needs the main thread")?;
        let (tell, answer) = std::sync::mpsc::channel();
        let panel = unsafe { NSSavePanel::savePanel(main) };
        let for_answer = panel.clone();
        let done = block2::RcBlock::new(move |response| {
            let path = unsafe { for_answer.URL().and_then(|u| u.path()) };
            let path = path.filter(|_| response == NSModalResponseOK).map(|p| PathBuf::from(p.to_string()));
            let _ = tell.send(path); // fails only if we no longer want it
        });
        unsafe {
            panel.setTitle(Some(&NSString::from_str(title)));
            panel.setMessage(Some(&NSString::from_str(title)));
            panel.setNameFieldStringValue(&NSString::from_str(name));
            // Old, but the replacement needs macOS 11 and another library.
            #[allow(deprecated)]
            panel.setAllowedFileTypes(Some(&NSArray::from_vec(vec![NSString::from_str(extension)])));
            panel.beginWithCompletionHandler(&done);
        }
        Ok(SaveDialog { panel, answer })
    }

    /// None while the dialog is open, then the chosen file, if any.
    pub fn answer(&self) -> Option<Option<PathBuf>> {
        self.answer.try_recv().ok()
    }
}

#[cfg(target_os = "macos")]
impl Drop for SaveDialog {
    fn drop(&mut self) {
        self.panel.orderOut(None);
    }
}

#[cfg(not(target_os = "macos"))]
pub struct SaveDialog;

#[cfg(not(target_os = "macos"))]
impl SaveDialog {
    pub fn open(_: &str, _: &str, _: &str) -> Result<SaveDialog, String> {
        Err("choosing a file is not written for this system yet".into())
    }

    pub fn answer(&self) -> Option<Option<PathBuf>> {
        Some(None)
    }
}
