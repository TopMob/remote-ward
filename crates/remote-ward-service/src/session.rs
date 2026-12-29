use crate::Handle;
use anyhow::{ensure, Result};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{LocalFree, HANDLE, HLOCAL},
        Security::{Authorization::ConvertSidToStringSidW, *},
        System::{RemoteDesktop::*, StationsAndDesktops::*, Threading::*},
    },
};

pub fn console() -> Option<u32> {
    // SAFETY: no pointers or ownership transfer.
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    (id != 0 && id != u32::MAX).then_some(id)
}

fn allowed(id: u32, info: WTSINFOEX_LEVEL1_W) -> bool {
    id != 0
        && id != u32::MAX
        && info.SessionId == id
        && info.SessionState == WTSActive
        && info.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
        && info.UserName[0] != 0
}

pub fn unlocked(id: u32) -> Result<bool> {
    let mut buffer = PWSTR::null();
    let mut size = 0;
    // SAFETY: WTS owns the allocation until WTSFreeMemory. Check length and
    // level before accessing the level-1 union member.
    unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            id,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        )?;
        ensure!(!buffer.is_null());
        let info = (size as usize >= size_of::<WTSINFOEXW>())
            .then(|| buffer.0.cast::<WTSINFOEXW>().read_unaligned());
        WTSFreeMemory(buffer.0.cast());
        Ok(info.is_some_and(|v| v.Level == 1 && allowed(id, v.Data.WTSInfoExLevel1)))
    }
}

pub fn on_default_desktop(id: u32) -> bool {
    let mut name = [0u16; 64];
    // SAFETY: the desktop handle stays open for the query. The byte bound
    // matches the fixed UTF-16 buffer, which is never read past its end.
    unsafe {
        let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return false;
        };
        let ok = GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
        .is_ok();
        let _ = CloseDesktop(desk);
        ok && String::from_utf16_lossy(name.split(|c| *c == 0).next().unwrap_or_default())
            .eq_ignore_ascii_case("default")
            && console() == Some(id)
    }
}

pub fn current(id: u32) -> Result<()> {
    let mut actual = 0;
    let mut token = HANDLE::default();
    // SAFETY: all output pointers refer to stack locals. The process pseudo
    // handle is borrowed, the returned token is owned.
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut actual)?;
        ensure!(actual == id && console() == Some(id));
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        ensure!(!elevated(&Handle::take(token))?);
    }
    Ok(())
}

fn elevated(token: &Handle) -> Result<bool> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0;
    // SAFETY: TokenElevation returns a fixed-size TOKEN_ELEVATION.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            size_of_val(&elevation) as u32,
            &mut length,
        )?;
    }
    Ok(elevation.TokenIsElevated != 0)
}

pub(super) fn user_sid(token: &Handle) -> Result<String> {
    let mut buffer = [0usize; 32];
    let mut size = 0;
    let mut sid = PWSTR::null();
    // SAFETY: the aligned buffer holds TOKEN_USER and its SID until conversion.
    // The string returned by ConvertSidToStringSidW is released by LocalFree.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut size,
        )?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let result = sid.to_string();
        let _ = LocalFree(HLOCAL(sid.0.cast()));
        Ok(result?)
    }
}

pub fn authorized_token(id: u32, owner: &str) -> Result<Option<Handle>> {
    let mut raw = HANDLE::default();
    // SAFETY: WTS returns a new primary token on success only.
    let token = unsafe {
        WTSQueryUserToken(id, &mut raw)?;
        Handle::take(raw)
    };
    if user_sid(&token)? != owner {
        return Ok(None);
    }
    ensure!(!elevated(&token)?, "elevated token");
    Ok(Some(token))
}

#[test]
fn only_unlocked_active_console_with_user_is_eligible() {
    let mut info = WTSINFOEX_LEVEL1_W {
        SessionId: 7,
        SessionState: WTSActive,
        SessionFlags: 1,
        ..Default::default()
    };
    assert!(!allowed(7, info));
    info.UserName[0] = 65;
    assert!(allowed(7, info));
    assert!(!allowed(8, info));
    for flags in [0, -1, 2] {
        info.SessionFlags = flags;
        assert!(!allowed(7, info));
    }
    info.SessionFlags = 1;
    info.SessionState = WTSDisconnected;
    assert!(!allowed(7, info));
    for invalid in [0, u32::MAX] {
        info.SessionState = WTSActive;
        info.SessionId = invalid;
        assert!(!allowed(invalid, info));
    }
}
