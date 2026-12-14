use crate::macos::{nsstring, nsstring_to_str};
use cocoa::appkit::{NSFilenamesPboardType, NSPasteboard, NSStringPboardType};
use cocoa::base::*;
use cocoa::foundation::NSArray;

pub struct Clipboard {
    pasteboard: id,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard {
    pub fn new() -> Self {
        let pasteboard = unsafe { NSPasteboard::generalPasteboard(nil) };
        if pasteboard.is_null() {
            log::warn!("NSPasteboard::generalPasteboard returned null");
        }
        Clipboard { pasteboard }
    }

    #[cfg(test)]
    fn from_pasteboard(pasteboard: id) -> Self {
        assert!(!pasteboard.is_null(), "pasteboard must not be null");
        Clipboard { pasteboard }
    }

    pub fn read(&self) -> anyhow::Result<String> {
        anyhow::ensure!(
            !self.pasteboard.is_null(),
            "NSPasteboard::generalPasteboard returned null"
        );
        unsafe {
            let plist = self.pasteboard.propertyListForType(NSFilenamesPboardType);
            if !plist.is_null() && plist.count() > 0 {
                let mut filenames = vec![];
                for i in 0..plist.count() {
                    filenames.push(
                        shlex::try_quote(nsstring_to_str(plist.objectAtIndex(i)))
                            .unwrap_or_else(|_| "".into()),
                    );
                }
                return Ok(filenames.join(" "));
            }
            let utf8_type = nsstring("public.utf8-plain-text");
            let utf8 = self.pasteboard.stringForType(*utf8_type);
            if !utf8.is_null() {
                let str = nsstring_to_str(utf8);
                return Ok(str.to_string());
            }
            let s = self.pasteboard.stringForType(NSStringPboardType);
            if !s.is_null() {
                let str = nsstring_to_str(s);
                return Ok(str.to_string());
            }
        }
        anyhow::bail!("pasteboard read returned empty");
    }

    pub fn write(&mut self, data: String) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.pasteboard.is_null(),
            "NSPasteboard::generalPasteboard returned null"
        );
        unsafe {
            self.pasteboard.clearContents();
            let success: BOOL = self
                .pasteboard
                .writeObjects(NSArray::arrayWithObject(nil, *nsstring(&data)));
            anyhow::ensure!(success == YES, "pasteboard write returned false");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cocoa::foundation::{NSAutoreleasePool, NSInteger};
    use objc::{msg_send, sel, sel_impl};

    struct UniquePasteboard {
        pb: id,
        pool: id,
    }

    impl UniquePasteboard {
        fn new() -> Self {
            unsafe {
                let pool = NSAutoreleasePool::new(nil);
                let pb: id = msg_send![objc::class!(NSPasteboard), pasteboardWithUniqueName];
                assert!(!pb.is_null(), "pasteboardWithUniqueName returned null");
                Self { pb, pool }
            }
        }
    }

    impl Drop for UniquePasteboard {
        fn drop(&mut self) {
            unsafe {
                let _: () = msg_send![self.pb, releaseGlobally];
                let _: () = msg_send![self.pool, drain];
            }
        }
    }

    #[test]
    fn empty_filenames_array_falls_back_to_string() {
        let guard = UniquePasteboard::new();
        unsafe {
            let types =
                NSArray::arrayWithObjects(nil, &[NSFilenamesPboardType, NSStringPboardType]);
            let _: NSInteger = msg_send![guard.pb, declareTypes: types owner: nil];
            let empty_array: id = NSArray::array(nil);
            let _: BOOL =
                msg_send![guard.pb, setPropertyList: empty_array forType: NSFilenamesPboardType];
            let _: BOOL =
                msg_send![guard.pb, setString: *nsstring("hello") forType: NSStringPboardType];

            let clip = Clipboard::from_pasteboard(guard.pb);
            let text = clip
                .read()
                .expect("empty filename array should fall back to string");
            assert_eq!(text, "hello");
        }
    }

    #[test]
    fn non_empty_filenames_array_returns_shell_quoted_paths() {
        let guard = UniquePasteboard::new();
        unsafe {
            let types = NSArray::arrayWithObject(nil, NSFilenamesPboardType);
            let _: NSInteger = msg_send![guard.pb, declareTypes: types owner: nil];
            let paths = NSArray::arrayWithObjects(
                nil,
                &[*nsstring("/tmp/a.txt"), *nsstring("/tmp/with space.txt")],
            );
            let _: BOOL =
                msg_send![guard.pb, setPropertyList: paths forType: NSFilenamesPboardType];

            let clip = Clipboard::from_pasteboard(guard.pb);
            let text = clip.read().expect("non-empty filenames should be readable");
            assert_eq!(text, "/tmp/a.txt '/tmp/with space.txt'");
        }
    }

    #[test]
    fn reads_public_utf8_plain_text_type() {
        let guard = UniquePasteboard::new();
        unsafe {
            let utf8_type = nsstring("public.utf8-plain-text");
            let types = NSArray::arrayWithObject(nil, *utf8_type);
            let _: NSInteger = msg_send![guard.pb, declareTypes: types owner: nil];
            let _: BOOL =
                msg_send![guard.pb, setString: *nsstring("utf8-paste-payload") forType: *utf8_type];

            let clip = Clipboard::from_pasteboard(guard.pb);
            let text = clip
                .read()
                .expect("public.utf8-plain-text should be readable");
            assert_eq!(text, "utf8-paste-payload");
        }
    }
}
