//! The host gamepad source (#136): XInput, through the existing
//! `windows-sys` bindings. `xinput1_4.dll` ships with Windows 8 and later.
//! Values are raw: no dead zone, smoothing or remapping is applied here.
use std::io;
use windows_sys::Win32::Foundation::{ERROR_DEVICE_NOT_CONNECTED, ERROR_SUCCESS};
use windows_sys::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK, XINPUT_GAMEPAD_DPAD_DOWN,
    XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP,
    XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB, XINPUT_GAMEPAD_RIGHT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
    XINPUT_STATE, XInputGetState,
};

/// XInput user indexes `0..PORTS`.
pub const PORTS: u8 = 4;

/// The `buttons` masks in positional order: south, east, west, north face
/// buttons; up, down, left, right; left and right shoulder; left and right
/// stick press; start; back.
pub const BUTTONS: [u16; 14] = [
    XINPUT_GAMEPAD_A,
    XINPUT_GAMEPAD_B,
    XINPUT_GAMEPAD_X,
    XINPUT_GAMEPAD_Y,
    XINPUT_GAMEPAD_DPAD_UP,
    XINPUT_GAMEPAD_DPAD_DOWN,
    XINPUT_GAMEPAD_DPAD_LEFT,
    XINPUT_GAMEPAD_DPAD_RIGHT,
    XINPUT_GAMEPAD_LEFT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_SHOULDER,
    XINPUT_GAMEPAD_LEFT_THUMB,
    XINPUT_GAMEPAD_RIGHT_THUMB,
    XINPUT_GAMEPAD_START,
    XINPUT_GAMEPAD_BACK,
];

/// Every mask in [`BUTTONS`]; `read` clears all other bits.
const KNOWN: u16 = {
    let mut all = 0;
    let mut i = 0;
    while i < BUTTONS.len() {
        all |= BUTTONS[i];
        i += 1;
    }
    all
};

/// One connected gamepad's raw state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gamepad {
    /// Masks from [`BUTTONS`]; other bits are never set.
    pub buttons: u16,
    /// Left, right: 0 released to 255.
    pub triggers: [u8; 2],
    /// Left x, left y, right x, right y; y is positive up.
    pub sticks: [i16; 4],
}

/// Reads the gamepad at `port`: `Ok(None)` when none is connected there.
/// A port at or above `PORTS` is `InvalidInput`; any other XInput failure
/// is returned as its OS error.
pub fn read(port: u8) -> io::Result<Option<Gamepad>> {
    if port >= PORTS {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut state = XINPUT_STATE::default();
    // SAFETY:
    // Operation: the FFI call `XInputGetState(dwUserIndex, pState)`.
    // Required contract (DEPENDENCY LEMMA, the documented Win32 XInput API as
    // bound by the pinned `windows-sys`): `pState` points to an `XINPUT_STATE`
    // the callee may write for the duration of the call; `dwUserIndex` is a
    // user index (out-of-range ones are reported as an error code, not UB).
    // The callee does not retain `pState` after it returns.
    // Evidence:
    // - TYPE FACT: `&mut state` coerces to a non-null, aligned `*mut
    //   XINPUT_STATE` to a live, initialized local of exactly that `repr(C)`
    //   type, valid for reads and writes of its whole size.
    // - LOCAL FACT: the exclusive borrow lasts for the call, so no other
    //   access path to `state` exists while the callee writes it.
    // - LOCAL FACT: `port < PORTS` (4) was checked above and is not mutated.
    // Postcondition: `state` holds plain integers only, so any bytes the
    // callee wrote are valid for its fields; nothing outlives the call.
    let result = unsafe { XInputGetState(u32::from(port), &mut state) };
    match result {
        ERROR_SUCCESS => {
            let pad = state.Gamepad;
            Ok(Some(Gamepad {
                buttons: pad.wButtons & KNOWN,
                triggers: [pad.bLeftTrigger, pad.bRightTrigger],
                sticks: [pad.sThumbLX, pad.sThumbLY, pad.sThumbRX, pad.sThumbRY],
            }))
        }
        ERROR_DEVICE_NOT_CONNECTED => Ok(None),
        // Win32 error codes are DWORDs; `io::Error` stores them bit-cast.
        code => Err(io::Error::from_raw_os_error(code.cast_signed())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_are_distinct_single_bits() {
        let all = BUTTONS.iter().fold(0u16, |all, b| {
            assert_eq!(b.count_ones(), 1);
            assert_eq!(all & b, 0);
            all | b
        });
        assert_eq!(all.count_ones(), 14);
        assert_eq!(all, KNOWN);
    }

    /// Real host call; this machine may or may not have a gamepad, so only
    /// the contract is checked: no failure, and only known buttons.
    #[test]
    fn reads_every_port_and_refuses_others() {
        for port in 0..PORTS {
            if let Some(pad) = read(port).unwrap() {
                assert_eq!(pad.buttons & !KNOWN, 0);
            }
        }
        assert_eq!(read(PORTS).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
