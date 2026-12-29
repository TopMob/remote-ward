use super::theme;
use semver::Version;
use std::{
    cmp::Ordering,
    ffi::c_void,
    ptr,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};
use windows::{core::w, Win32::Networking::WinHttp::*};

const LIMIT: usize = 512 * 1024;
const INVALID: &str = "Не удалось проверить сведения о выпуске GitHub";
const NETWORK: &str = "Нет ответа GitHub. Проверьте сеть и доступ по HTTPS.";
const MISSING: &str = "Публичный стабильный выпуск на GitHub не найден.";

struct Internet(*mut c_void);
impl Internet {
    fn new(raw: *mut c_void) -> windows::core::Result<Self> {
        if raw.is_null() {
            Err(windows::core::Error::from_win32())
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one successfully opened synchronous WinHTTP handle.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn request() -> windows::core::Result<(u32, Vec<u8>)> {
    let started = Instant::now();
    // SAFETY: no asynchronous callbacks. Session and connection outlive the request.
    // Header and body lengths describe the exact buffers passed to WinHTTP.
    unsafe {
        let session = Internet::new(WinHttpOpen(
            w!("Remote-Ward"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 4000, 4000, 4000, 5000)?;
        let connection = Internet::new(WinHttpConnect(session.0, w!("api.github.com"), 443, 0))?;
        let req = Internet::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            w!("/repos/TopMob/remote-ward/releases/latest"),
            None,
            None,
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let disabled =
            WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS;
        WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )?;
        let headers: Vec<u16> = "Accept: application/vnd.github+json\r\n"
            .encode_utf16()
            .collect();
        WinHttpSendRequest(req.0, Some(&headers), None, 0, 0, 0)?;
        WinHttpReceiveResponse(req.0, ptr::null_mut())?;
        let mut status = 0u32;
        let mut size = size_of_val(&status) as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            None,
            Some(ptr::addr_of_mut!(status).cast()),
            &mut size,
            ptr::null_mut(),
        )?;
        let mut body = Vec::new();
        if status == 200 {
            let mut chunk = [0u8; 8192];
            loop {
                if started.elapsed() > Duration::from_secs(15) {
                    return Err(windows::core::Error::from_hresult(
                        windows::Win32::Foundation::ERROR_TIMEOUT.to_hresult(),
                    ));
                }
                let mut n = 0;
                WinHttpReadData(req.0, chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut n)?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n as usize]);
                if body.len() > LIMIT {
                    break;
                }
            }
        }
        Ok((status, body))
    }
}

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn compare(status: u32, body: &[u8], current: &str) -> Result<String, &'static str> {
    match status {
        404 => return Err(MISSING),
        403 | 429 => return Err("GitHub ограничил запросы. Повторите позже."),
        200 if body.len() <= LIMIT => {}
        _ => return Err(INVALID),
    }
    let release: Release = serde_json::from_slice(body).map_err(|_| INVALID)?;
    if release.draft || release.prerelease || release.tag_name.len() > 64 {
        return Err(INVALID);
    }
    let tag = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);
    let version = Version::parse(tag).map_err(|_| INVALID)?;
    if !version.pre.is_empty() {
        return Err(INVALID);
    }
    let installed = Version::parse(current).map_err(|_| INVALID)?;
    Ok(match version.cmp_precedence(&installed) {
        Ordering::Greater => format!("Доступна версия {version}. Обновляйте оба ПК вместе."),
        Ordering::Equal => format!("Установлена последняя стабильная версия {version}."),
        Ordering::Less => format!("Установленная версия новее выпуска {version} на GitHub."),
    })
}

#[derive(Default)]
pub(super) struct Updates {
    pending: Option<Receiver<String>>,
    result: Option<String>,
}

impl Updates {
    fn start(&mut self) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.result = None;
        self.pending = Some(rx);
        let _ = std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                let result = request()
                    .map_err(|_| NETWORK)
                    .and_then(|(status, body)| compare(status, &body, env!("CARGO_PKG_VERSION")));
                let _ = tx.send(result.unwrap_or_else(str::to_owned));
            });
    }
    pub(super) fn draw(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(200))
                }
                result => {
                    self.pending = None;
                    self.result = Some(result.unwrap_or_else(|_| "Проверка прервана".into()));
                }
            }
        }
        theme::card(theme::CARD_PADDING).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::section_title("Обновления"));
            ui.label(format!("Remote-Ward {} · протокол v{}",env!("CARGO_PKG_VERSION"),core_protocol::PROTOCOL_VERSION));
            ui.label(theme::dim("Только проверка версии на GitHub. Совместимость с другим ПК проверяется на вкладке подключения."));
            if self.pending.is_some() {
                ui.spinner();
            } else if ui.button("Проверить обновления").clicked() {
                self.start();
            }
            if let Some(message)=&self.result { ui.label(message); }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_precedence_uses_semantic_versions() {
        let data = br#"{"tag_name":"v1.10.0","draft":false,"prerelease":false}"#;
        for (installed, prefix) in [
            ("1.9.9", "Доступна"),
            ("1.10.0+build", "Установлена"),
            ("2.0.0", "Установленная"),
        ] {
            assert!(compare(200, data, installed).unwrap().starts_with(prefix));
        }
    }

    #[test]
    fn missing_invalid_and_unstable_releases_do_not_claim_up_to_date() {
        assert_eq!(compare(404, &[], "1.0.0"), Err(MISSING));
        for status in [301, 403, 429, 500] {
            assert!(compare(status, &[], "1.0.0").is_err());
        }
        for data in [
            r#"{"tag_name":"v2.0.0""#,
            r#"{"tag_name":"1.0.0-beta","draft":false,"prerelease":false}"#,
            r#"{"tag_name":"1.0.0","draft":true,"prerelease":false}"#,
            r#"{"tag_name":"https://example.invalid","draft":false,"prerelease":false}"#,
        ] {
            assert_eq!(compare(200, data.as_bytes(), "1.0.0"), Err(INVALID));
        }
        assert_eq!(compare(200, &vec![0; LIMIT + 1], "1.0.0"), Err(INVALID));
    }

    #[test]
    #[ignore = "contacts the public GitHub releases API"]
    fn check_public_release_endpoint() {
        let (status, body) = request().unwrap();
        println!("GitHub releases HTTP {status}");
        assert!(status == 404 || compare(status, &body, env!("CARGO_PKG_VERSION")).is_ok());
    }
}
