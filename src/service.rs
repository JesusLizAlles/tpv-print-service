//! Servicio de Windows. El propio ejecutable se registra en el administrador de servicios (sin
//! envoltorios como WinSW): arranca solo con el equipo, corre como LocalSystem y, si se cae,
//! Windows lo vuelve a arrancar a los 2, 10 y 30 segundos.

use std::ffi::{OsStr, OsString};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl,
    ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
    ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::config::data_dir;
use crate::log::{self, Source};
use crate::version::{PRODUCT, SERVICE_ID};

/// Argumento con el que Windows arranca el ejecutable como servicio.
pub const SERVICE_ARG: &str = "--service";

const DESCRIPTION: &str = "Agente de impresión del TPV: imprime tickets y comandas en las impresoras de este equipo.";
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;

define_windows_service!(ffi_service_main, service_main);

/// Se llama cuando Windows arranca el ejecutable con [`SERVICE_ARG`].
pub fn run_dispatcher() -> Result<(), String> {
    service_dispatcher::start(SERVICE_ID, ffi_service_main).map_err(|e| describe(&e))
}

fn service_main(_args: Vec<OsString>) {
    let dir = data_dir();
    log::to_file(&dir);
    if let Err(e) = run_service(&dir) {
        log::error(Source::Sistema, format!("El servicio se ha detenido con un error: {e}"));
    }
}

fn run_service(dir: &std::path::Path) -> Result<(), String> {
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            stop.cancel();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(SERVICE_ID, handler).map_err(|e| describe(&e))?;
    let report = |state: ServiceState, exit: u32, wait: Duration| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: if exit == 0 { ServiceExitCode::NO_ERROR } else { ServiceExitCode::ServiceSpecific(exit) },
            checkpoint: 0,
            wait_hint: wait,
            process_id: None,
        });
    };
    report(ServiceState::Running, 0, Duration::ZERO);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = rt.block_on(crate::app::run(dir, shutdown.clone()));
    report(ServiceState::StopPending, 0, Duration::from_secs(5));
    rt.shutdown_timeout(Duration::from_secs(2));
    // Con código de error, Windows aplica las acciones de recuperación (volver a arrancar).
    report(ServiceState::Stopped, u32::from(result.is_err()), Duration::ZERO);
    result
}

fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
    ServiceManager::local_computer(None::<&str>, access)
        .map_err(|e| format!("No se pudo abrir el administrador de servicios: {}", describe(&e)))
}

fn os_error(e: &windows_service::Error) -> Option<i32> {
    match e {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

fn describe(e: &windows_service::Error) -> String {
    match e {
        windows_service::Error::Winapi(io) => io.to_string(),
        other => other.to_string(),
    }
}

/// Registra el servicio o, si ya existe, actualiza su configuración (ruta del ejecutable incluida).
pub fn install() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let info = ServiceInfo {
        name: SERVICE_ID.into(),
        display_name: PRODUCT.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments: vec![SERVICE_ARG.into()],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let scm = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::CHANGE_CONFIG | ServiceAccess::START;
    let (service, what) = match scm.open_service(SERVICE_ID, access) {
        Ok(s) => {
            s.change_config(&info).map_err(|e| format!("No se pudo actualizar el servicio: {}", describe(&e)))?;
            (s, "actualizado")
        }
        Err(e) if os_error(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            let s = scm
                .create_service(&info, access)
                .map_err(|e| format!("No se pudo registrar el servicio: {}", describe(&e)))?;
            (s, "registrado")
        }
        Err(e) => return Err(format!("No se pudo abrir el servicio: {}", describe(&e))),
    };
    service.set_description(DESCRIPTION).map_err(|e| describe(&e))?;
    let restart = |secs| ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(secs) };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart(2), restart(10), restart(30)]),
        })
        .map_err(|e| describe(&e))?;
    // También si el servicio termina con un código de error sin haberse caído.
    service.set_failure_actions_on_non_crash_failures(true).map_err(|e| describe(&e))?;
    Ok(format!("Servicio {SERVICE_ID} {what}"))
}

pub fn start() -> Result<String, String> {
    let scm = manager(ServiceManagerAccess::CONNECT)?;
    let service =
        scm.open_service(SERVICE_ID, ServiceAccess::START | ServiceAccess::QUERY_STATUS).map_err(|e| describe(&e))?;
    if service.query_status().map_err(|e| describe(&e))?.current_state == ServiceState::Running {
        return Ok("El servicio ya estaba arrancado".into());
    }
    service.start(&[] as &[&OsStr]).map_err(|e| format!("No se pudo arrancar el servicio: {}", describe(&e)))?;
    wait_for(&service, ServiceState::Running, Duration::from_secs(30))?;
    Ok("Servicio arrancado".into())
}

/// Para el servicio y espera a que el proceso termine (el instalador necesita sustituir el .exe).
pub fn stop() -> Result<String, String> {
    let scm = manager(ServiceManagerAccess::CONNECT)?;
    let service = match scm.open_service(SERVICE_ID, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS) {
        Ok(s) => s,
        Err(e) if os_error(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            return Ok("El servicio no está registrado".into());
        }
        Err(e) => return Err(describe(&e)),
    };
    match service.stop() {
        Ok(_) => {}
        Err(e) if os_error(&e) == Some(ERROR_SERVICE_NOT_ACTIVE) => return Ok("El servicio ya estaba parado".into()),
        Err(e) => return Err(format!("No se pudo parar el servicio: {}", describe(&e))),
    }
    wait_for(&service, ServiceState::Stopped, Duration::from_secs(30))?;
    Ok("Servicio parado".into())
}

pub fn restart() -> Result<String, String> {
    stop()?;
    start()
}

pub fn uninstall() -> Result<String, String> {
    stop()?;
    let scm = manager(ServiceManagerAccess::CONNECT)?;
    let service = match scm.open_service(SERVICE_ID, ServiceAccess::DELETE) {
        Ok(s) => s,
        Err(e) if os_error(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            return Ok("El servicio no está registrado".into());
        }
        Err(e) => return Err(describe(&e)),
    };
    service.delete().map_err(|e| format!("No se pudo quitar el servicio: {}", describe(&e)))?;
    Ok("Servicio quitado".into())
}

fn wait_for(service: &windows_service::service::Service, state: ServiceState, timeout: Duration) -> Result<(), String> {
    let start = Instant::now();
    loop {
        let current = service.query_status().map_err(|e| describe(&e))?.current_state;
        if current == state {
            return Ok(());
        }
        if start.elapsed() > timeout {
            return Err(format!("El servicio sigue en {current:?} tras {} s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
