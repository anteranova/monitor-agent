// Agente de Farant: se registra con el token de registro, guarda el token
// definitivo y cada 10 segundos envía consumos al centro por HTTPS.
// El histórico se guarda en un SQLite local. Windows y Linux.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use sysinfo::{Disks, System};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SERVIDOR_DEFECTO: &str = "https://farant.davsanco.es";

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    servidor: String,
    token: String,
}

fn carpeta_datos() -> PathBuf {
    // Carpeta general, independiente de dónde esté el ejecutable.
    if cfg!(windows) {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
        PathBuf::from(base).join("Farant")
    } else if std::env::var("FARANT_DATA_DIR").is_ok() {
        PathBuf::from(std::env::var("FARANT_DATA_DIR").unwrap())
    } else {
        PathBuf::from("/etc/farant")
    }
}

fn ruta_config() -> PathBuf { carpeta_datos().join("farant-agent.json") }
fn ruta_bd() -> PathBuf { carpeta_datos().join("historico.sqlite") }

fn guardar_config(cfg: &Config) {
    let carpeta = carpeta_datos();
    let _ = std::fs::create_dir_all(&carpeta);
    let ruta = ruta_config();
    std::fs::write(&ruta, serde_json::to_string_pretty(cfg).unwrap())
        .expect("no se pudo guardar la configuración");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ruta, std::fs::Permissions::from_mode(0o600));
    }
}

fn leer_config() -> Option<Config> {
    let texto = std::fs::read_to_string(ruta_config()).ok()?;
    serde_json::from_str(&texto).ok()
}

fn abrir_bd() -> rusqlite::Connection {
    let _ = std::fs::create_dir_all(carpeta_datos());
    let bd = rusqlite::Connection::open(ruta_bd()).expect("no se pudo abrir el histórico local");
    bd.execute_batch(
        "CREATE TABLE IF NOT EXISTS metricas (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            fecha TEXT NOT NULL,
            cpu REAL NOT NULL,
            ram REAL NOT NULL,
            disco REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_metricas_fecha ON metricas(fecha);",
    ).expect("no se pudo crear la tabla de métricas");
    bd
}

#[derive(Deserialize)]
struct RespuestaRegistro { token: String }

async fn registrar(cliente: &reqwest::Client, servidor: &str, token_registro: &str) -> Result<Config, String> {
    let hostname = System::host_name().unwrap_or_else(|| "sin-nombre".into());
    let so = format!("{} {}", System::name().unwrap_or_default(), System::os_version().unwrap_or_default());
    let resp = cliente.post(format!("{servidor}/api/agente/registro"))
        .json(&serde_json::json!({
            "token": token_registro,
            "hostname": hostname,
            "sistema_operativo": so.trim(),
            "version": VERSION
        }))
        .send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("el centro rechazó el registro ({})", resp.status()));
    }
    let datos: RespuestaRegistro = resp.json().await.map_err(|e| e.to_string())?;
    Ok(Config { servidor: servidor.to_string(), token: datos.token })
}

fn medir(sistema: &mut System, discos: &Disks) -> (f32, f32, f32) {
    sistema.refresh_cpu_usage();
    sistema.refresh_memory();
    let cpu = sistema.global_cpu_usage();
    let ram = if sistema.total_memory() > 0 {
        sistema.used_memory() as f32 * 100.0 / sistema.total_memory() as f32
    } else { 0.0 };
    let (mut total, mut libre) = (0u64, 0u64);
    for disco in discos.list() {
        total += disco.total_space();
        libre += disco.available_space();
    }
    let disco = if total > 0 { (total - libre) as f32 * 100.0 / total as f32 } else { 0.0 };
    (cpu, ram, disco)
}

#[cfg(windows)]
fn instalar_servicio_windows() {
    // Doble clic: crear el servicio de sí mismo, arrancarlo y cerrarse.
    let exe = std::env::current_exe().expect("ruta del ejecutable");
    let bin = format!("\"{}\" --servicio", exe.display());
    let crear = std::process::Command::new("sc.exe")
        .args(["create", "FarantAgent", "binPath=", &bin, "start=", "auto",
               "DisplayName=", "Farant Agent"])
        .output();
    match crear {
        Ok(salida) if salida.status.success() => println!("Servicio FarantAgent creado."),
        Ok(_) => println!("El servicio ya existía, se actualiza la ruta."),
        Err(e) => { eprintln!("No se pudo crear el servicio: {e}"); std::process::exit(1); }
    }
    let _ = std::process::Command::new("sc.exe")
        .args(["config", "FarantAgent", "binPath=", &bin, "start=", "auto"]).output();
    let _ = std::process::Command::new("sc.exe")
        .args(["description", "FarantAgent", "Agente de monitorización de Farant"]).output();
    match std::process::Command::new("sc.exe").args(["start", "FarantAgent"]).output() {
        Ok(salida) if salida.status.success() => println!("Servicio arrancado. Ya puedes cerrar esta ventana."),
        _ => println!("Servicio creado. Arrancará solo con Windows."),
    }
}

#[cfg(windows)]
mod servicio_windows {
    use std::ffi::OsString;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    define_windows_service!(ffi_service_main, service_main);

    pub fn ejecutar() {
        service_dispatcher::start("FarantAgent", ffi_service_main)
            .expect("no se pudo arrancar como servicio");
    }

    fn service_main(_args: Vec<OsString>) {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handler = move |control| -> ServiceControlHandlerResult {
            match control {
                ServiceControl::Stop => { let _ = tx.send(()); ServiceControlHandlerResult::NoError }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };
        let status_handle = service_control_handler::register("FarantAgent", handler)
            .expect("registro del servicio");
        let estado = |state| ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: ServiceControlAccept::STOP,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: std::time::Duration::default(),
            process_id: None,
        };
        let _ = status_handle.set_service_status(estado(ServiceState::Running));
        let hilo = std::thread::spawn(|| {
            tokio::runtime::Runtime::new().unwrap().block_on(crate::ejecutar_agente());
        });
        let _ = rx.recv();
        let _ = status_handle.set_service_status(estado(ServiceState::Stopped));
        std::process::exit(0);
    }
}

fn main() {
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--servicio") {
            servicio_windows::ejecutar();
            return;
        }
        // Doble clic o ejecución normal: registrarse si aún no hay
        // configuración (el token puede venir incrustado en la descarga),
        // instalarse como servicio y cerrarse.
        tokio::runtime::Runtime::new().unwrap().block_on(registrar_si_hace_falta());
        instalar_servicio_windows();
        return;
    }
    #[cfg(not(windows))]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--servicio") || std::env::var("FARANT_NO_INSTALL").is_ok() {
            tokio::runtime::Runtime::new().unwrap().block_on(ejecutar_agente());
            return;
        }
        // Ejecución normal en Linux: registrarse si trae token, crear el
        // servicio systemd de sí mismo, arrancarlo y cerrarse.
        tokio::runtime::Runtime::new().unwrap().block_on(registrar_si_hace_falta());
        instalar_servicio_systemd();
    }
}

#[cfg(not(windows))]
fn instalar_servicio_systemd() {
    let exe = std::env::current_exe().expect("ruta del ejecutable");
    let destino = format!("/usr/local/bin/farant-agent-{VERSION}");
    if exe.to_string_lossy() != destino {
        if let Err(e) = std::fs::copy(&exe, &destino) {
            eprintln!("No se pudo copiar a {destino}: {e}. Ejecútalo con sudo.");
            std::process::exit(1);
        }
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&destino, std::fs::Permissions::from_mode(0o755));
    }
    let unidad = format!(
        "[Unit]\nDescription=Farant Agent\nAfter=network-online.target\nWants=network-online.target\n\n         [Service]\nExecStart={destino} --servicio\nRestart=always\nRestartSec=5\n\n         [Install]\nWantedBy=multi-user.target\n");
    if let Err(e) = std::fs::write("/etc/systemd/system/farant-agent.service", unidad) {
        eprintln!("No se pudo crear el servicio: {e}. Ejecútalo con sudo.");
        std::process::exit(1);
    }
    let _ = std::process::Command::new("systemctl").arg("daemon-reload").status();
    match std::process::Command::new("systemctl").args(["enable", "--now", "farant-agent"]).status() {
        Ok(estado) if estado.success() => println!("Servicio farant-agent creado y arrancado. Ya queda corriendo como servicio."),
        _ => { eprintln!("El servicio se creó pero no arrancó; revisa: systemctl status farant-agent"); std::process::exit(1); }
    }
}

fn token_incrustado() -> Option<String> {
    // El enlace de descarga sirve el ejecutable con el token de registro
    // añadido al final del archivo, tras esta marca. Así el cliente solo
    // descarga y hace doble clic, sin copiar ningún token.
    let exe = std::env::current_exe().ok()?;
    let datos = std::fs::read(exe).ok()?;
    let cola = &datos[datos.len().saturating_sub(4096)..];
    let marca: &[u8] = b"\nFARANT_TOKEN_REGISTRO=";
    let pos = cola.windows(marca.len()).rposition(|v| v == marca)?;
    let resto = &cola[pos + marca.len()..];
    let fin = resto.iter().position(|b| *b == b'\n').unwrap_or(resto.len());
    let token = std::str::from_utf8(&resto[..fin]).ok()?.trim().to_string();
    // Formato uuid.uuid: descarta la marca literal que lleva el propio código.
    let partes: Vec<&str> = token.split('.').collect();
    let es_uuid = |t: &str| t.len() == 36 && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if partes.len() == 2 && partes.iter().all(|t| es_uuid(t)) { Some(token) } else { None }
}

fn token_registro_disponible() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.get(1).filter(|a| *a != "--servicio").cloned()
        .or_else(|| std::env::var("FARANT_TOKEN_REGISTRO").ok())
        .or_else(token_incrustado)
}

async fn registrar_si_hace_falta() {
    if leer_config().is_some() { return; }
    let servidor = std::env::var("FARANT_SERVIDOR").unwrap_or_else(|_| SERVIDOR_DEFECTO.into());
    if let Some(token) = token_registro_disponible() {
        let cliente = reqwest::Client::new();
        if let Ok(cfg) = registrar(&cliente, &servidor, &token).await {
            guardar_config(&cfg);
            println!("Registrado. Token definitivo guardado.");
        }
    }
}

async fn ejecutar_agente() {
    let servidor = std::env::var("FARANT_SERVIDOR").unwrap_or_else(|_| SERVIDOR_DEFECTO.into());
    let cliente = reqwest::Client::new();

    // 1) Configuración: si ya hay token definitivo, usarlo; si no, registrarse
    //    con el token que venga como argumento o en FARANT_TOKEN_REGISTRO.
    let cfg = match leer_config() {
        Some(cfg) => cfg,
        None => {
            let token_registro = token_registro_disponible()
                .unwrap_or_else(|| {
                    eprintln!("Uso: farant-agent <token-de-registro>");
                    std::process::exit(2);
                });
            println!("Registrando el agente en {servidor}…");
            match registrar(&cliente, &servidor, &token_registro).await {
                Ok(cfg) => {
                    guardar_config(&cfg);
                    println!("Registrado. Token definitivo guardado en {}", ruta_config().display());
                    cfg
                }
                Err(e) => { eprintln!("Error de registro: {e}"); std::process::exit(1); }
            }
        }
    };

    // 2) Bucle de monitorización cada 10 segundos.
    let bd = abrir_bd();
    let mut sistema = System::new_all();
    let discos = Disks::new_with_refreshed_list();
    sistema.refresh_cpu_usage();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    println!("Farant Agent {VERSION} en marcha. Enviando consumos cada 10 segundos.");
    loop {
        let (cpu, ram, disco) = medir(&mut sistema, &discos);
        let fecha = chrono::Utc::now().to_rfc3339();
        let _ = bd.execute(
            "INSERT INTO metricas (fecha, cpu, ram, disco) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![fecha, cpu, ram, disco],
        );
        let envio = cliente.post(format!("{}/api/agente/polling", cfg.servidor))
            .json(&serde_json::json!({
                "token": cfg.token,
                "version": VERSION,
                "metricas": { "cpu": (cpu * 10.0).round() / 10.0,
                              "ram": (ram * 10.0).round() / 10.0,
                              "disco": (disco * 10.0).round() / 10.0 }
            }))
            .send().await;
        match envio {
            Ok(resp) if resp.status().is_success() => {
                println!("{fecha} CPU {cpu:.1}% RAM {ram:.1}% Disco {disco:.1}%");
            }
            Ok(resp) => eprintln!("El centro respondió {}", resp.status()),
            Err(e) => eprintln!("Sin conexión con el centro: {e}"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}
