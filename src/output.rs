//! Getting text into whatever app has focus: simulated Unicode keystrokes, or
//! clipboard + Ctrl+V with the previous clipboard restored afterwards.

use std::time::{Duration, Instant};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RETURN, VK_RWIN, VK_SHIFT,
};

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn send(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
}

fn modifiers_down() -> bool {
    [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .iter()
        .any(|vk| unsafe { GetAsyncKeyState(vk.0 as i32) } as u16 & 0x8000 != 0)
}

/// Keys still held from the hotkey would turn typed letters into shortcuts
/// (Ctrl+S…). Wait until they are released.
fn wait_for_modifiers() {
    let deadline = Instant::now() + Duration::from_secs(3);
    while modifiers_down() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Type text with KEYEVENTF_UNICODE (works regardless of keyboard layout).
pub fn type_text(text: &str) {
    if text.is_empty() {
        return;
    }
    wait_for_modifiers();
    let mut batch = Vec::with_capacity(128);
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            batch.push(key(VK_RETURN, 0, KEYBD_EVENT_FLAGS(0)));
            batch.push(key(VK_RETURN, 0, KEYEVENTF_KEYUP));
        } else {
            let mut units = [0u16; 2];
            for &u in ch.encode_utf16(&mut units).iter() {
                batch.push(key(VIRTUAL_KEY(0), u, KEYEVENTF_UNICODE));
                batch.push(key(VIRTUAL_KEY(0), u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
        }
        if batch.len() >= 96 {
            send(&batch);
            batch.clear();
            // Give slow targets (Electron, terminals) a moment to keep up.
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    send(&batch);
}

/// Paste via the clipboard, then put the user's clipboard back.
pub fn paste_text(text: &str) {
    if text.is_empty() {
        return;
    }
    let Ok(mut clipboard) = arboard::Clipboard::new() else {
        type_text(text);
        return;
    };
    let previous = clipboard.get_text().ok();
    if clipboard.set_text(text.to_string()).is_err() {
        type_text(text);
        return;
    }
    wait_for_modifiers();
    std::thread::sleep(Duration::from_millis(30));
    send(&[
        key(VK_CONTROL, 0, KEYBD_EVENT_FLAGS(0)),
        key(VIRTUAL_KEY(b'V' as u16), 0, KEYBD_EVENT_FLAGS(0)),
        key(VIRTUAL_KEY(b'V' as u16), 0, KEYEVENTF_KEYUP),
        key(VK_CONTROL, 0, KEYEVENTF_KEYUP),
    ]);
    // Restore once the target app has read it (only if nobody changed it since).
    std::thread::sleep(Duration::from_millis(600));
    if let Some(previous) = previous {
        if clipboard.get_text().ok().as_deref() == Some(text) {
            let _ = clipboard.set_text(previous);
        }
    }
}
