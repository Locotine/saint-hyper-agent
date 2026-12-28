// FILE: cua_host/windows_input.rs
// Purpose: Finds password fields, and lets go of keys and buttons that a driver may have held
// down when it was ended.
// Layer: Desktop Computer-Use host.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT,
    VIRTUAL_KEY, VK_LBUTTON, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_RBUTTON,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};

/// Whether a window shows a password field. The driver does not tell one from another field.
fn has_password_field(window_id: u64) -> windows::core::Result<bool> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, TreeScope_Subtree, UIA_IsPasswordPropertyId,
    };
    unsafe {
        // Fails only on a thread that has COM already, which serves as well.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let window = automation.ElementFromHandle(HWND(window_id as usize as *mut _))?;
        let secret = automation.CreatePropertyCondition(UIA_IsPasswordPropertyId, &true.into())?;
        // Nothing found comes back as an error with the code of success.
        match window.FindFirst(TreeScope_Subtree, &secret) {
            Ok(_) => Ok(true),
            Err(error) if error.code().is_ok() => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Typing into a window with a password field is left to the person. A window that does not
/// answer counts as one.
pub(super) async fn asks_for_a_password(window_id: u64) -> bool {
    let look = tokio::task::spawn_blocking(move || has_password_field(window_id));
    let look = tokio::time::timeout(std::time::Duration::from_secs(5), look).await;
    !matches!(look, Ok(Ok(Ok(false))))
}

const MODIFIERS: [VIRTUAL_KEY; 8] = [
    VK_LSHIFT,
    VK_RSHIFT,
    VK_LCONTROL,
    VK_RCONTROL,
    VK_LMENU,
    VK_RMENU,
    VK_LWIN,
    VK_RWIN,
];

fn is_down(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

pub(super) fn release_held() {
    let keys = MODIFIERS
        .into_iter()
        .filter(|key| is_down(*key))
        .map(|key| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        });
    let buttons = [
        (VK_LBUTTON, MOUSEEVENTF_LEFTUP),
        (VK_RBUTTON, MOUSEEVENTF_RIGHTUP),
        (VK_MBUTTON, MOUSEEVENTF_MIDDLEUP),
    ];
    let buttons = buttons.into_iter().filter(|(button, _)| is_down(*button));
    let buttons = buttons.map(|(_, release)| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: release,
                ..Default::default()
            },
        },
    });
    let releases: Vec<INPUT> = keys.chain(buttons).collect();
    if releases.is_empty() {
        return;
    }
    let size = i32::try_from(std::mem::size_of::<INPUT>()).unwrap_or(0);
    let sent = unsafe { SendInput(&releases, size) };
    if usize::try_from(sent).ok() != Some(releases.len()) {
        eprintln!("[saint-desktop-rust] Computer could not release every held key.");
    }
}
