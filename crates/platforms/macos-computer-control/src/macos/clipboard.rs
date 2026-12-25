//! Text on the general `NSPasteboard`, read and written the way `pbpaste` and
//! `pbcopy` do.

use lingxi_core::host::computer_control::ComputerError;
use objc2::{
    msg_send,
    rc::{autoreleasepool, Retained},
    runtime::ProtocolObject,
    ClassType,
};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSString};

/// `generalPasteboard` is declared to return an object, but returns nil in a
/// process without a pasteboard server, for example in some launchd daemons.
/// The typed binding would panic there.
fn general() -> Result<Retained<NSPasteboard>, ComputerError> {
    // SAFETY: The class method takes no arguments and returns an autoreleased
    // pasteboard or nil.
    let pasteboard: Option<Retained<NSPasteboard>> =
        unsafe { msg_send![NSPasteboard::class(), generalPasteboard] };
    pasteboard.ok_or_else(|| {
        ComputerError::Other(
            "clipboard init failed: The selected clipboard is not supported with the current \
             system configuration."
                .into(),
        )
    })
}

/// Returns the text of the first item that has any.
pub(super) fn read_text() -> Result<String, ComputerError> {
    autoreleasepool(|_| {
        let pasteboard = general()?;
        read_from(&pasteboard)
    })
}

pub(super) fn write_text(text: &str) -> Result<(), ComputerError> {
    autoreleasepool(|_| {
        let pasteboard = general()?;
        write_to(&pasteboard, text)
    })
}

fn read_from(pasteboard: &NSPasteboard) -> Result<String, ComputerError> {
    let items = pasteboard.pasteboardItems().ok_or_else(|| {
        ComputerError::Other(
            "clipboard read failed: Unknown error while interacting with the clipboard: \
             NSPasteboard#pasteboardItems errored"
                .into(),
        )
    })?;
    // SAFETY: AppKit initializes the constant when it is loaded.
    let text = unsafe { NSPasteboardTypeString };
    items
        .iter()
        .find_map(|item| item.stringForType(text))
        .map(|text| text.to_string())
        .ok_or_else(|| {
            ComputerError::Other(
                "clipboard read failed: The clipboard contents were not available in the \
                 requested format or the clipboard is empty."
                    .into(),
            )
        })
}

fn write_to(pasteboard: &NSPasteboard, text: &str) -> Result<(), ComputerError> {
    pasteboard.clearContents();
    let text = ProtocolObject::from_retained(NSString::from_str(text));
    if pasteboard.writeObjects(&NSArray::from_retained_slice(&[text])) {
        Ok(())
    } else {
        Err(ComputerError::Other(
            "clipboard write failed: Unknown error while interacting with the clipboard: \
             NSPasteboard#writeObjects: returned false"
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pasteboard of its own keeps the user's clipboard untouched.
    #[test]
    fn text_survives_a_round_trip_and_replaces_older_text() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        assert!(read_from(&pasteboard).is_err(), "a new pasteboard is empty");
        for text in ["first", "zweite Zeile\nüöä 中文 🦀", ""] {
            write_to(&pasteboard, text).unwrap();
            assert_eq!(read_from(&pasteboard).unwrap(), text);
        }
        pasteboard.clearContents();
        assert!(read_from(&pasteboard).is_err());
        // SAFETY: The method takes no arguments, returns nothing, and nothing
        // uses the pasteboard after this.
        let () = unsafe { msg_send![&*pasteboard, releaseGlobally] };
    }
}
