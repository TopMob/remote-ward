use windows::{
    core::w,
    Win32::{Foundation::ERROR_SERVICE_DOES_NOT_EXIST, System::Services::*},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    Absent,
    Stopped,
    Unknown,
    Running(&'static str),
}

impl ServiceStatus {
    pub fn owns_host(self) -> bool {
        matches!(self, Self::Running(_))
    }
}

fn detail(text: &str, pid: u32) -> &'static str {
    let Some((id, status)) = text.trim().split_once(' ') else {
        return "Состояние хоста недоступно";
    };
    if id.parse() != Ok(pid) {
        return "Обновление состояния хоста";
    }
    match status {
        "waiting" => "Ожидание входа или разблокировки",
        "other" => "Вход выполнен под другой учётной записью",
        "session" => "Не удалось проверить сеанс или права пользователя",
        "starting" => "Запуск хоста",
        "ready" => "Хост готов к подключению",
        "stopping" => "Остановка хоста",
        "busy" => "UDP-порт уже занят. Остановите другой хост",
        "access" => "Ошибка доступа к настройкам или событиям службы",
        "desktop" => "Рабочий стол недоступен",
        "restore" => "Проверьте восстановление дисплеев",
        "launch" => "Не удалось запустить процесс хоста",
        "failed" => "Сбой хоста. Ожидание повтора",
        "timeout" => "Хост не ответил вовремя",
        _ => "Состояние хоста недоступно",
    }
}

pub fn service_status() -> ServiceStatus {
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0;
    // SAFETY: local SCM, query-only handles closed exactly once. The output
    // slice covers the initialized fixed-size status structure.
    unsafe {
        let Ok(manager) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return ServiceStatus::Unknown;
        };
        let service = OpenServiceW(manager, w!("RemoteWard"), SERVICE_QUERY_STATUS);
        let _ = CloseServiceHandle(manager);
        let service = match service {
            Ok(s) => s,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                return ServiceStatus::Absent
            }
            Err(_) => return ServiceStatus::Unknown,
        };
        let buffer = std::slice::from_raw_parts_mut(
            std::ptr::addr_of_mut!(status).cast(),
            size_of_val(&status),
        );
        let result =
            QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(buffer), &mut needed);
        let _ = CloseServiceHandle(service);
        if result.is_err() {
            return ServiceStatus::Unknown;
        }
    }
    match status.dwCurrentState {
        SERVICE_STOPPED => ServiceStatus::Stopped,
        SERVICE_STOP_PENDING => ServiceStatus::Running("Остановка службы"),
        SERVICE_RUNNING => {
            let text = std::env::var_os("ProgramFiles")
                .map(std::path::PathBuf::from)
                .and_then(|p| {
                    std::fs::read_to_string(p.join("Remote-Ward Service").join("status")).ok()
                })
                .unwrap_or_default();
            ServiceStatus::Running(detail(&text, status.dwProcessId))
        }
        _ => ServiceStatus::Running("Запуск службы"),
    }
}

#[test]
fn stale_and_untrusted_status_cannot_claim_readiness() {
    assert_ne!(detail("23 ready", 42), detail("42 ready", 42));
    assert_ne!(detail("42 unexpected", 42), detail("42 ready", 42));
    assert!(ServiceStatus::Running("waiting").owns_host());
    assert!(!ServiceStatus::Stopped.owns_host());
    assert!(!ServiceStatus::Absent.owns_host());
}
