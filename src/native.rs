//! Win32 controls driven with their own messages, where UI Automation's route
//! to them is not what a person's input does: it changes a list's selection
//! without telling the application, marks edited text as unmodified, and runs a
//! button's handler inside the call that pressed it.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomationElement};
use windows::Win32::UI::Controls::{
    COMBOBOXINFO, EM_REPLACESEL, EM_SETSEL, GetComboBoxInfo, TCM_GETCURSEL, TCM_SETCURFOCUS,
    TCM_SETCURSEL, TCS_BUTTONS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, CB_FINDSTRINGEXACT, CB_GETCURSEL, CB_GETDROPPEDSTATE, CB_SETCURSEL, CB_SHOWDROPDOWN,
    CBN_SELCHANGE, CBN_SELENDOK, CBS_DROPDOWNLIST, CBS_HASSTRINGS, CBS_OWNERDRAWFIXED,
    CBS_OWNERDRAWVARIABLE, ES_MULTILINE, GWL_STYLE, GetDlgCtrlID, GetParent, GetWindowLongPtrW,
    LBN_SELCHANGE, LBS_NOTIFY, PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COMMAND,
};

use crate::semantic::{MAYBE_SENT, NOT_SENT, ValueEdit};

const MESSAGE_TIMEOUT_MS: u32 = 5_000;

/// The kinds of control this module knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Edit,
    Button,
    ListBox,
    ComboBox,
    Tabs,
}

/// Toolkits that subclass a system control keep its class name as a part of
/// theirs (`WindowsForms10.EDIT.app.0.1`).
fn kind_of_class(class: &str) -> Option<Kind> {
    class.split('.').find_map(|part| {
        let part = part.to_ascii_lowercase();
        match part.as_str() {
            "edit" => Some(Kind::Edit),
            "button" => Some(Kind::Button),
            // A combo box's drop-down list.
            "listbox" | "combolbox" => Some(Kind::ListBox),
            "combobox" => Some(Kind::ComboBox),
            "systabcontrol32" => Some(Kind::Tabs),
            _ if part.starts_with("richedit") => Some(Kind::Edit),
            _ => None,
        }
    })
}

/// A Win32 control behind a UI Automation element.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Control {
    pub kind: Kind,
    window: HWND,
}

impl Control {
    pub fn of(element: &IUIAutomationElement) -> Option<Self> {
        let window = unsafe { element.CurrentNativeWindowHandle() }.ok()?;
        let class = unsafe { element.CurrentClassName() }.ok()?.to_string();
        let kind = kind_of_class(&class)?;
        (!window.0.is_null()).then_some(Self { kind, window })
    }

    /// The list box, combo box or tab control an item belongs to: its parent, or
    /// the one above it for a list inside a combo box.
    pub fn around_item(automation: &IUIAutomation, item: &IUIAutomationElement) -> Option<Self> {
        let walker = unsafe { automation.RawViewWalker() }.ok()?;
        let mut current = item.clone();
        for _ in 0..2 {
            current = unsafe { walker.GetParentElement(&current) }.ok()?;
            if let Some(control) = Self::of(&current) {
                return match control.kind {
                    Kind::ListBox => Some(control.combo_box().unwrap_or(control)),
                    Kind::ComboBox | Kind::Tabs => Some(control),
                    _ => None,
                };
            }
        }
        None
    }

    /// The combo box whose drop-down list this is.
    fn combo_box(self) -> Option<Self> {
        let mut info = COMBOBOXINFO {
            cbSize: size_of::<COMBOBOXINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetComboBoxInfo(self.window, &mut info) }.ok()?;
        (!info.hwndCombo.0.is_null()).then_some(Self {
            kind: Kind::ComboBox,
            window: info.hwndCombo,
        })
    }

    fn style(self) -> i32 {
        unsafe { GetWindowLongPtrW(self.window, GWL_STYLE) as i32 }
    }

    fn send(self, message: u32, wparam: usize, lparam: isize) -> Result<isize, String> {
        let mut result = 0usize;
        let answered = unsafe {
            SendMessageTimeoutW(
                self.window,
                message,
                WPARAM(wparam),
                LPARAM(lparam),
                SMTO_ABORTIFHUNG,
                MESSAGE_TIMEOUT_MS,
                Some(&mut result),
            )
        };
        if answered.0 == 0 {
            Err(format!("The control did not answer. {MAYBE_SENT}"))
        } else {
            Ok(result as isize)
        }
    }

    /// Tells the application what the control would tell it after a person's
    /// input. Posted, because the handler may open a dialog and not return.
    fn notify(self, code: u32) -> Result<(), String> {
        let parent = unsafe { GetParent(self.window) }
            .map_err(|error| format!("The control has no parent: {error}. {MAYBE_SENT}"))?;
        let id = unsafe { GetDlgCtrlID(self.window) } as usize & 0xFFFF;
        let wparam = WPARAM((code as usize) << 16 | id);
        unsafe {
            PostMessageW(
                Some(parent),
                WM_COMMAND,
                wparam,
                LPARAM(self.window.0 as isize),
            )
        }
        .map_err(|error| format!("The application was not told: {error}. {MAYBE_SENT}"))
    }

    /// Clicks a button. Returns before the click is handled.
    pub fn click(self) -> Result<(), String> {
        unsafe { PostMessageW(Some(self.window), BM_CLICK, WPARAM(0), LPARAM(0)) }
            .map_err(|error| format!("The click was refused: {}. {NOT_SENT}", error.message()))
    }

    /// Edits an edit control's text the way typing does.
    ///
    /// `ValuePattern.SetValue` on these is `WM_SETTEXT`, which clears the
    /// modified flag: the application then closes the document without offering
    /// to save it. Replacing the selection marks the text modified, notifies
    /// the application, respects the field's length limit and can be undone.
    pub fn edit_text(self, text: &str, edit: ValueEdit) -> Result<(), String> {
        let text = if self.style() & ES_MULTILINE != 0 {
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            text.to_string()
        };
        let text = wide(&text);
        let (start, end) = match edit {
            ValueEdit::Replace => (0, -1),
            // Past the end, which the control clamps to the end.
            ValueEdit::Append => (i32::MAX as usize, i32::MAX as isize),
            ValueEdit::Prepend => (0, 0),
        };
        self.send(EM_SETSEL, start, end)?;
        self.send(EM_REPLACESEL, 1, text.as_ptr() as isize)?;
        Ok(())
    }

    /// Reports a list box's new selection to the application.
    pub fn notify_list_selection(self) -> Result<(), String> {
        if self.style() & LBS_NOTIFY == 0 {
            return Ok(());
        }
        self.notify(LBN_SELCHANGE)
    }

    /// The selected tab of a tab control, when selecting one needs
    /// [`Self::switch_tab`].
    pub fn current_tab(self) -> Option<isize> {
        (self.kind == Kind::Tabs && self.style() as u32 & TCS_BUTTONS == 0)
            .then(|| self.send(TCM_GETCURSEL, 0, 0).ok())
            .flatten()
    }

    /// Turns a tab selected without the application knowing into one it is told
    /// about. The message that tells it does nothing for a tab that is selected
    /// already, so the tab from before comes first.
    pub fn switch_tab(self, before: isize) -> Result<(), String> {
        let now = self.send(TCM_GETCURSEL, 0, 0)?;
        if now >= 0 && now != before {
            self.send(TCM_SETCURSEL, before as usize, 0)?;
            self.send(TCM_SETCURFOCUS, now as usize, 0)?;
        }
        Ok(())
    }

    /// Whether this is a combo box that knows its items by their text.
    pub fn offers_item_text(self) -> bool {
        let style = self.style();
        self.kind == Kind::ComboBox
            && (style & (CBS_OWNERDRAWFIXED | CBS_OWNERDRAWVARIABLE) == 0
                || style & CBS_HASSTRINGS != 0)
    }

    /// Whether a combo box holds nothing but its items, with no text to edit.
    pub fn is_fixed_list(self) -> bool {
        self.style() & CBS_DROPDOWNLIST == CBS_DROPDOWNLIST
    }

    /// Selects a combo box's item by its exact text, ignoring case. Returns
    /// whether that changed anything, or `None` when it has no such item.
    pub fn select_combo_item(self, text: &str) -> Result<Option<bool>, String> {
        let wide = wide(text);
        let find =
            |after: isize| self.send(CB_FINDSTRINGEXACT, after as usize, wide.as_ptr() as isize);
        let index = find(-1)?;
        if index < 0 {
            return Ok(None);
        }
        // The search wraps around, so a second match is any other index.
        if find(index)? != index {
            return Err(format!(
                "The combo box has several items {text:?}. {NOT_SENT}"
            ));
        }
        if self.send(CB_GETCURSEL, 0, 0)? == index {
            return Ok(Some(false));
        }
        if self.send(CB_SETCURSEL, index as usize, 0)? != index {
            return Err(format!("The combo box did not take {text:?}. {NOT_SENT}"));
        }
        self.notify(CBN_SELENDOK)?;
        self.notify(CBN_SELCHANGE)?;
        Ok(Some(true))
    }

    pub fn is_dropped_down(self) -> Result<bool, String> {
        Ok(self.send(CB_GETDROPPEDSTATE, 0, 0)? != 0)
    }

    pub fn drop_down(self, open: bool) -> Result<(), String> {
        self.send(CB_SHOWDROPDOWN, open as usize, 0).map(|_| ())
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_are_recognized_inside_toolkit_class_names() {
        for (class, kind) in [
            ("Edit", Some(Kind::Edit)),
            ("RICHEDIT50W", Some(Kind::Edit)),
            ("RichEditD2DPT", Some(Kind::Edit)),
            ("WindowsForms10.EDIT.app.0.1", Some(Kind::Edit)),
            ("Button", Some(Kind::Button)),
            (
                "WindowsForms10.SysTabControl32.app.0.141b42a_r6_ad1",
                Some(Kind::Tabs),
            ),
            ("ComboLBox", Some(Kind::ListBox)),
            (
                "WindowsForms10.COMBOBOX.app.0.141b42a_r6_ad1",
                Some(Kind::ComboBox),
            ),
            ("TextBox", None),
            ("Chrome_RenderWidgetHostHWND", None),
            ("EditorSurface", None),
        ] {
            assert_eq!(kind_of_class(class), kind, "{class}");
        }
    }
}
