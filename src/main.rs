// Agente de Farant: se conecta con el token de registro firmado y espera
// a que el usuario configure el servidor en el panel; entonces recibe el
// token definitivo, lo guarda, mantiene una petición HTTPS persistente
// de escucha para recibir comandos al instante y cada 10 segundos envía
// consumos.
// El histórico se guarda en un SQLite local. Windows y Linux.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use sysinfo::{Disks, ProcessesToUpdate, System, Users};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SERVIDOR_DEFECTO: &str = "https://farant.es";

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    servidor: String,
    token: String,
}

fn carpeta_datos() -> PathBuf {
    // Carpeta general, independiente de dónde esté el ejecutable.
    if let Ok(dir) = std::env::var("FARANT_DATA_DIR") {
        if !dir.is_empty() { return PathBuf::from(dir); }
    }
    if cfg!(windows) {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
        PathBuf::from(base).join("Farant")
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

#[derive(Serialize, Deserialize)]
struct ConfigRegistro { servidor: String, token_registro: String }

fn ruta_registro() -> PathBuf { carpeta_datos().join("farant-registro.json") }

fn guardar_registro(servidor: &str, token_registro: &str) {
    let _ = std::fs::create_dir_all(carpeta_datos());
    let datos = ConfigRegistro { servidor: servidor.to_string(), token_registro: token_registro.to_string() };
    let _ = std::fs::write(ruta_registro(), serde_json::to_string_pretty(&datos).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(ruta_registro(), std::fs::Permissions::from_mode(0o600));
    }
}

fn leer_registro() -> Option<ConfigRegistro> {
    serde_json::from_str(&std::fs::read_to_string(ruta_registro()).ok()?).ok()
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
        CREATE INDEX IF NOT EXISTS idx_metricas_fecha ON metricas(fecha);
        CREATE TABLE IF NOT EXISTS servicios_monitorizados (
            id TEXT PRIMARY KEY,
            nombre TEXT NOT NULL,
            exe TEXT NOT NULL DEFAULT '',
            usuario TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS servicios_historico (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            servicio_id TEXT NOT NULL,
            fecha TEXT NOT NULL,
            cpu REAL NOT NULL,
            ram_mb REAL NOT NULL,
            instancias INTEGER NOT NULL,
            estado TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_servicios_historico ON servicios_historico(servicio_id, fecha);
        CREATE TABLE IF NOT EXISTS configuracion_local (
            clave TEXT PRIMARY KEY,
            valor TEXT NOT NULL
        );",
    ).expect("no se pudo crear la tabla de métricas");
    bd
}

// ===== Relevo entre versiones (auto-update, paso 1) =====
// Pueden coexistir dos servicios de versiones distintas. Solo uno es
// el activo: el que envía métricas, mantiene la escucha persistente y
// responde tasks. El otro queda en espera vigilando.
//
// Quién manda se decide con un fichero de estado compartido en la
// carpeta de datos (activo.json: versión, pid y latido). El activo
// refresca su latido cada 5 s. Reglas:
// - Sin estado o latido caducado (>30 s): quien lo vea reclama.
// - Una versión más nueva en espera reclama tras 10 s de gracia; la
//   anterior ve que el estado ya no es suyo y se retira a esperar
//   (queda como rollback: si la nueva deja de latir, retoma).
// - Versión igual o menor que la activa: espera sin tocar nada.
// Así nunca hay dos enviando métricas ni dos escuchas peleándose.
#[derive(Serialize, Deserialize, Clone)]
struct EstadoActivo { version: String, pid: u32, latido: i64 }

fn ruta_estado_activo() -> PathBuf { carpeta_datos().join("activo.json") }

fn leer_estado_activo() -> Option<EstadoActivo> {
    serde_json::from_str(&std::fs::read_to_string(ruta_estado_activo()).ok()?).ok()
}

fn escribir_estado_activo() {
    let _ = std::fs::create_dir_all(carpeta_datos());
    let estado = EstadoActivo {
        version: VERSION.to_string(),
        pid: std::process::id(),
        latido: chrono::Utc::now().timestamp(),
    };
    let _ = std::fs::write(ruta_estado_activo(),
        serde_json::to_string_pretty(&estado).unwrap());
}

/// Compara versiones "x.y.z" numéricamente.
fn version_mayor(a: &str, b: &str) -> bool {
    let partes = |v: &str| v.split('.')
        .map(|n| n.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    partes(a) > partes(b)
}

fn sin_relevo() -> bool { std::env::var("FARANT_SIN_RELEVO").is_ok() }

/// Espera hasta ser el activo y reclama el puesto escribiendo el
/// estado. Devuelve cuando este proceso manda.
async fn esperar_turno() {
    if sin_relevo() { return; }
    let mi_pid = std::process::id();
    let mut esperando_desde: Option<std::time::Instant> = None;
    loop {
        let ahora = chrono::Utc::now().timestamp();
        match leer_estado_activo() {
            None => { escribir_estado_activo(); return; }
            Some(e) if e.pid == mi_pid => { escribir_estado_activo(); return; }
            Some(e) if ahora - e.latido > 30 => {
                println!("El agente activo ({} pid {}) no late desde hace {} s. Tomando el relevo.",
                    e.version, e.pid, ahora - e.latido);
                escribir_estado_activo(); return;
            }
            Some(e) if version_mayor(VERSION, &e.version) => {
                let desde = *esperando_desde.get_or_insert_with(std::time::Instant::now);
                if desde.elapsed() >= std::time::Duration::from_secs(10) {
                    println!("Versión {VERSION} más nueva que la activa ({}). Reclamando el puesto; la anterior queda en espera.",
                        e.version);
                    escribir_estado_activo(); return;
                }
            }
            Some(e) => {
                if esperando_desde.is_none() {
                    println!("Agente {} (pid {}) activo. Esta versión ({VERSION}) queda en espera vigilando.",
                        e.version, e.pid);
                }
                esperando_desde = Some(std::time::Instant::now());
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// ¿Sigo siendo el activo? Refresca el latido si lo soy.
fn sigo_activo() -> bool {
    if sin_relevo() { return true; }
    match leer_estado_activo() {
        Some(e) if e.pid == std::process::id() => { escribir_estado_activo(); true }
        _ => false,
    }
}

fn nombre_servicio() -> String {
    if cfg!(windows) { format!("FarantAgent-{VERSION}") }
    else { format!("farant-agent-{VERSION}") }
}

#[derive(Deserialize)]
struct RespuestaRegistro { estado: Option<String>, token: Option<String> }

// Se conecta como pendiente y espera, latiendo cada 10 segundos, hasta
// que el usuario configure el servidor en el panel y el centro entregue
// el token definitivo. Si el agente se para antes, no queda nada creado.
async fn registrar(cliente: &reqwest::Client, servidor: &str, token_registro: &str) -> Result<Config, String> {
    let hostname = System::host_name().unwrap_or_else(|| "sin-nombre".into());
    let so = format!("{} {}", System::name().unwrap_or_default(), System::os_version().unwrap_or_default());
    let mut avisado = false;
    loop {
        let resp = cliente.post(format!("{servidor}/api/agente/registro"))
            .json(&serde_json::json!({
                "token": token_registro,
                "hostname": hostname,
                "sistema_operativo": so.trim(),
                "version": VERSION
            }))
            .send().await;
        match resp {
            Ok(resp) if resp.status().is_success() => {
                let datos: RespuestaRegistro = resp.json().await.map_err(|e| e.to_string())?;
                if let Some(token) = datos.token {
                    return Ok(Config { servidor: servidor.to_string(), token });
                }
                if !avisado {
                    println!("Conectado. Esperando a que configures el servidor en el panel de Farant…");
                    avisado = true;
                }
            }
            Ok(resp) => return Err(format!("el centro rechazó el registro ({})", resp.status())),
            Err(e) => eprintln!("Sin conexión con el centro: {e}. Reintentando…"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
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
    // Doble clic: copiarse a la carpeta de datos con nombre versionado,
    // crear el servicio FarantAgent-<version>, arrancarlo y cerrarse.
    // El servicio antiguo sin versión se para y se borra (migración);
    // otros servicios versionados se quedan: el relevo decide quién
    // manda y la versión anterior sirve de rollback.
    let exe = std::env::current_exe().expect("ruta del ejecutable");
    let destino_dir = carpeta_datos().join("bin");
    let _ = std::fs::create_dir_all(&destino_dir);
    let destino = destino_dir.join(format!("farant-agent-{VERSION}.exe"));
    if exe != destino {
        if let Err(e) = std::fs::copy(&exe, &destino) {
            eprintln!("No se pudo copiar a {}: {e}. Ejecuta el ejecutable como administrador.", destino.display());
            std::process::exit(1);
        }
    }
    // Migración: fuera el servicio sin versión de antes de 0.5.8.
    let _ = std::process::Command::new("sc.exe").args(["stop", "FarantAgent"]).output();
    let _ = std::process::Command::new("sc.exe").args(["delete", "FarantAgent"]).output();
    let nombre = nombre_servicio();
    let bin = format!("\"{}\" --servicio", destino.display());
    let display = format!("Farant Agent {VERSION}");
    let crear = std::process::Command::new("sc.exe")
        .args(["create", &nombre, "binPath=", &bin, "start=", "auto",
               "DisplayName=", &display])
        .output();
    match crear {
        Ok(salida) if salida.status.success() => println!("Servicio {nombre} creado."),
        Ok(_) => println!("El servicio {nombre} ya existía, se actualiza la ruta."),
        Err(e) => { eprintln!("No se pudo crear el servicio: {e}"); std::process::exit(1); }
    }
    let _ = std::process::Command::new("sc.exe")
        .args(["config", &nombre, "binPath=", &bin, "start=", "auto"]).output();
    let _ = std::process::Command::new("sc.exe")
        .args(["description", &nombre, "Agente de monitorización de Farant"]).output();
    match std::process::Command::new("sc.exe").args(["start", &nombre]).output() {
        Ok(salida) if salida.status.success() =>
            println!("Servicio {nombre} arrancado. Ya puedes cerrar esta ventana."),
        _ => println!("Servicio {nombre} creado. Arrancará solo con Windows. Si no arrancó, ejecútame como administrador."),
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
        service_dispatcher::start(crate::nombre_servicio(), ffi_service_main)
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
        let status_handle = service_control_handler::register(crate::nombre_servicio(), handler)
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

#[cfg(windows)]
fn desinstalar_servicio_windows() {
    // --uninstall: parar y borrar el servicio sin versión y todos los
    // versionados FarantAgent-<version>. La configuración y el
    // histórico local se conservan.
    let salida = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
               "Get-Service -Name 'FarantAgent*' -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name"])
        .output();
    let nombres: Vec<String> = match salida {
        Ok(salida) => String::from_utf8_lossy(&salida.stdout)
            .lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
        Err(e) => { eprintln!("No se pudo listar servicios: {e}"); std::process::exit(1); }
    };
    if nombres.is_empty() {
        println!("No había ningún servicio FarantAgent instalado. Nada que desinstalar.");
        return;
    }
    for nombre in &nombres {
        let _ = std::process::Command::new("sc.exe").args(["stop", nombre]).output();
        match std::process::Command::new("sc.exe").args(["delete", nombre]).output() {
            Ok(salida) if salida.status.success() => println!("Servicio {nombre} desinstalado."),
            _ => {
                eprintln!("Sin permisos para borrar {nombre}. Ejecuta el ejecutable como administrador.");
                std::process::exit(1);
            }
        }
    }
    let _ = std::fs::remove_file(ruta_estado_activo());
    println!("La configuración y el histórico local se conservan.");
}

#[cfg(not(windows))]
fn desinstalar_servicio_systemd() {
    // --uninstall: parar y borrar la unidad sin versión y todas las
    // versionadas farant-agent-<version>. La configuración y el
    // histórico local se conservan.
    let mut unidades: Vec<String> = Vec::new();
    if let Ok(entradas) = std::fs::read_dir("/etc/systemd/system") {
        for entrada in entradas.flatten() {
            let nombre = entrada.file_name().to_string_lossy().to_string();
            if nombre == "farant-agent.service"
                || (nombre.starts_with("farant-agent-") && nombre.ends_with(".service")) {
                unidades.push(nombre);
            }
        }
    }
    if unidades.is_empty() {
        println!("No había ningún servicio farant-agent instalado. Nada que desinstalar.");
        return;
    }
    for unidad in &unidades {
        let servicio = unidad.trim_end_matches(".service");
        match std::process::Command::new("systemctl").args(["disable", "--now", servicio]).output() {
            Ok(salida) if salida.status.success() => {}
            Ok(salida) => {
                let texto = String::from_utf8_lossy(&salida.stderr).to_string();
                eprintln!("No se pudo parar {servicio}: {}. Ejecuta el ejecutable con sudo.", texto.trim());
                std::process::exit(1);
            }
            Err(e) => { eprintln!("No se pudo ejecutar systemctl: {e}"); std::process::exit(1); }
        }
        if let Err(e) = std::fs::remove_file(format!("/etc/systemd/system/{unidad}")) {
            eprintln!("No se pudo borrar {unidad}: {e}. Ejecuta el ejecutable con sudo.");
            std::process::exit(1);
        }
        println!("Servicio {servicio} desinstalado.");
    }
    let _ = std::process::Command::new("systemctl").arg("daemon-reload").status();
    let _ = std::fs::remove_file(ruta_estado_activo());
    println!("La configuración y el histórico local se conservan.");
}

fn main() {
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--uninstall") {
            desinstalar_servicio_windows();
            return;
        }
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
        if args.iter().any(|a| a == "--uninstall") {
            desinstalar_servicio_systemd();
            return;
        }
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
    // Migración: fuera la unidad sin versión de antes de 0.5.8. Otras
    // unidades versionadas se quedan: el relevo decide quién manda y
    // la versión anterior sirve de rollback.
    let _ = std::process::Command::new("systemctl")
        .args(["disable", "--now", "farant-agent"]).output();
    let _ = std::fs::remove_file("/etc/systemd/system/farant-agent.service");
    let nombre = nombre_servicio();
    let unidad = format!(
        "[Unit]\nDescription=Farant Agent {VERSION}\nAfter=network-online.target\nWants=network-online.target\n\n         [Service]\nExecStart={destino} --servicio\nRestart=always\nRestartSec=5\n\n         [Install]\nWantedBy=multi-user.target\n");
    if let Err(e) = std::fs::write(format!("/etc/systemd/system/{nombre}.service"), unidad) {
        eprintln!("No se pudo crear el servicio: {e}. Ejecútalo con sudo.");
        std::process::exit(1);
    }
    let _ = std::process::Command::new("systemctl").arg("daemon-reload").status();
    match std::process::Command::new("systemctl").args(["enable", "--now", &nombre]).status() {
        Ok(estado) if estado.success() => println!("Servicio {nombre} creado y arrancado. Ya queda corriendo como servicio."),
        _ => { eprintln!("El servicio se creó pero no arrancó; revisa: systemctl status {nombre}"); std::process::exit(1); }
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
    // Token firmado base64url.base64url (o legado uuid.uuid): descarta la
    // marca literal que lleva el propio código.
    let partes: Vec<&str> = token.split('.').collect();
    let valido = |t: &str| t.len() >= 20 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if partes.len() == 2 && partes.iter().all(|t| valido(t)) { Some(token) } else { None }
}

fn token_registro_disponible() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.get(1).filter(|a| *a != "--servicio").cloned()
        .or_else(|| std::env::var("FARANT_TOKEN_REGISTRO").ok())
        .or_else(token_incrustado)
}

async fn registrar_si_hace_falta() {
    if leer_config().is_some() { return; }
    // El servicio esperara a la configuracion; aqui solo se deja guardado
    // el token de registro (en Linux el ejecutable se copia y perderia el
    // token incrustado).
    let servidor = std::env::var("FARANT_SERVIDOR").unwrap_or_else(|_| SERVIDOR_DEFECTO.into());
    if let Some(token) = token_registro_disponible() {
        guardar_registro(&servidor, &token);
        println!("Token de registro guardado. El servicio se conectara y esperara a que configures el servidor en el panel.");
    }
}


#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct ServicioMonitorizado {
    id: String,
    nombre: String,
    #[serde(default)]
    exe: String,
    #[serde(default)]
    usuario: String,
}

fn cargar_servicios(bd: &rusqlite::Connection) -> Vec<ServicioMonitorizado> {
    let mut stmt = match bd.prepare("SELECT id, nombre, exe, usuario FROM servicios_monitorizados ORDER BY nombre") {
        Ok(s) => s, Err(_) => return Vec::new(),
    };
    let filas = stmt.query_map([], |f| Ok(ServicioMonitorizado {
        id: f.get(0)?, nombre: f.get(1)?, exe: f.get(2)?, usuario: f.get(3)?,
    }));
    match filas { Ok(it) => it.filter_map(|r| r.ok()).collect(), Err(_) => Vec::new() }
}

fn guardar_servicios(bd: &rusqlite::Connection, servicios: &[ServicioMonitorizado]) {
    let _ = bd.execute("DELETE FROM servicios_monitorizados", []);
    for sv in servicios {
        let _ = bd.execute(
            "INSERT OR REPLACE INTO servicios_monitorizados (id, nombre, exe, usuario) VALUES (?1,?2,?3,?4)",
            rusqlite::params![sv.id, sv.nombre, sv.exe, sv.usuario]);
    }
    println!("Servicios a monitorizar actualizados: {}", servicios.len());
}

fn aplicaciones_activas(bd: &rusqlite::Connection) -> bool {
    bd.query_row("SELECT valor FROM configuracion_local WHERE clave='aplicaciones_activas'",
        [], |f| f.get::<_, String>(0)).map(|v| v == "1").unwrap_or(false)
}

fn guardar_aplicaciones_activas(bd: &rusqlite::Connection, activas: bool) {
    let _ = bd.execute(
        "INSERT OR REPLACE INTO configuracion_local (clave, valor) VALUES ('aplicaciones_activas', ?1)",
        rusqlite::params![if activas { "1" } else { "0" }]);
    println!("Monitorización de aplicaciones {}.",
        if activas { "activada: se enviarán procesos y servicios del sistema en cada ciclo" }
        else { "desactivada" });
}

fn usuario_de(usuarios: &Users, proceso: &sysinfo::Process) -> String {
    proceso.user_id()
        .and_then(|uid| usuarios.get_user_by_id(uid))
        .map(|u| u.name().to_string())
        .unwrap_or_default()
}

fn listar_procesos(sistema: &System, usuarios: &Users) -> serde_json::Value {
    let mut lista: Vec<serde_json::Value> = sistema.processes().values().filter(|pr| pr.thread_kind().is_none()).map(|pr| {
        serde_json::json!({
            "pid": pr.pid().as_u32(),
            "nombre": pr.name().to_string_lossy(),
            "usuario": usuario_de(usuarios, pr),
            "exe": pr.exe().map(|e| e.to_string_lossy().to_string()).unwrap_or_default(),
            "cpu": (pr.cpu_usage() * 10.0).round() / 10.0,
            "ram_mb": (pr.memory() as f64 / 1048576.0 * 10.0).round() / 10.0
        })
    }).collect();
    lista.sort_by(|a, b| b["cpu"].as_f64().unwrap_or(0.0)
        .partial_cmp(&a["cpu"].as_f64().unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
    lista.truncate(2000);
    serde_json::Value::Array(lista)
}


/// Normaliza el estado de un servicio del sistema a un vocabulario
/// común Windows/Linux: corriendo, parado, pausado, arrancando,
/// deteniendose o desconocido.
fn estado_servicio_normalizado(original: &str) -> &'static str {
    match original.trim().to_lowercase().as_str() {
        "running" | "active" => "corriendo",
        "stopped" | "inactive" | "dead" => "parado",
        "paused" => "pausado",
        "start pending" | "activating" => "arrancando",
        "stop pending" | "deactivating" => "deteniendose",
        "failed" => "parado",
        _ => "desconocido",
    }
}

fn tipo_inicio_normalizado(original: &str) -> &'static str {
    match original.trim().to_lowercase().as_str() {
        "auto" | "automatic" | "enabled" | "enabled-runtime" => "automatico",
        "manual" | "static" | "indirect" | "generated" | "transient" => "manual",
        "disabled" | "masked" | "masked-runtime" => "deshabilitado",
        _ => "desconocido",
    }
}

/// Lista todos los servicios del sistema operativo con su estado.
/// Windows: Win32_Service vía PowerShell (nombre, visible, estado,
/// tipo de inicio y PID). Linux: systemd (unidad, descripción,
/// estado activo/sub, tipo de inicio y PID principal). El backend
/// correlaciona esta lista con los procesos de cada aplicación
/// reconocida; así se ve, por ejemplo, PostgreSQL parado en
/// servicios pero con el proceso corriendo.
#[cfg(windows)]
fn listar_servicios_sistema() -> serde_json::Value {
    let salida = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
               "Get-CimInstance Win32_Service | Select-Object Name,DisplayName,State,StartMode,ProcessId | ConvertTo-Json -Compress"])
        .output();
    let Ok(salida) = salida else { return serde_json::json!([]) };
    if !salida.status.success() { return serde_json::json!([]) }
    let texto = String::from_utf8_lossy(&salida.stdout);
    let datos: serde_json::Value = serde_json::from_str(texto.trim())
        .unwrap_or_else(|_| serde_json::json!([]));
    // ConvertTo-Json devuelve objeto si solo hay un servicio.
    let lista = match datos { serde_json::Value::Array(a) => a, otro => vec![otro] };
    serde_json::Value::Array(lista.iter().map(|sv| {
        let estado_original = sv.get("State").and_then(|v| v.as_str()).unwrap_or("");
        let inicio_original = sv.get("StartMode").and_then(|v| v.as_str()).unwrap_or("");
        serde_json::json!({
            "nombre": sv.get("Name").and_then(|v| v.as_str()).unwrap_or(""),
            "nombre_visible": sv.get("DisplayName").and_then(|v| v.as_str()).unwrap_or(""),
            "estado": estado_servicio_normalizado(estado_original),
            "estado_original": estado_original,
            "tipo_inicio": tipo_inicio_normalizado(inicio_original),
            "pid": sv.get("ProcessId").and_then(|v| v.as_u64()).unwrap_or(0),
        })
    }).collect())
}

#[cfg(not(windows))]
fn listar_servicios_sistema() -> serde_json::Value {
    let salida = std::process::Command::new("systemctl")
        .args(["show", "--all", "--type=service",
               "-p", "Id", "-p", "Description", "-p", "ActiveState",
               "-p", "SubState", "-p", "UnitFileState", "-p", "MainPID"])
        .output();
    let Ok(salida) = salida else { return serde_json::json!([]) };
    if !salida.status.success() { return serde_json::json!([]) }
    let texto = String::from_utf8_lossy(&salida.stdout);
    let mut lista = Vec::new();
    for bloque in texto.split("\n\n") {
        let mut campos = std::collections::HashMap::new();
        for linea in bloque.lines() {
            if let Some((k, v)) = linea.split_once('=') {
                campos.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        let Some(id) = campos.get("Id") else { continue };
        if id.is_empty() { continue; }
        let nombre = id.strip_suffix(".service").unwrap_or(id).to_string();
        let activo = campos.get("ActiveState").cloned().unwrap_or_default();
        let sub = campos.get("SubState").cloned().unwrap_or_default();
        let estado_original = if sub.is_empty() { activo.clone() }
            else { format!("{activo}/{sub}") };
        // Un servicio activo pero "exited" (oneshot) no está corriendo.
        let estado = if activo == "active" && sub == "exited" { "parado" }
            else { estado_servicio_normalizado(&activo) };
        lista.push(serde_json::json!({
            "nombre": nombre,
            "nombre_visible": campos.get("Description").cloned().unwrap_or_default(),
            "estado": estado,
            "estado_original": estado_original,
            "tipo_inicio": tipo_inicio_normalizado(
                campos.get("UnitFileState").map(|s| s.as_str()).unwrap_or("")),
            "pid": campos.get("MainPID").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
        }));
    }
    serde_json::Value::Array(lista)
}

fn coincide(sv: &ServicioMonitorizado, nombre: &str, exe: &str, usuario: &str) -> bool {
    // Identidad estable nombre+exe+usuario (no pid): si un campo no se pudo
    // leer en alguna de las dos partes, no descarta la coincidencia.
    if !sv.nombre.eq_ignore_ascii_case(nombre) { return false; }
    if !sv.exe.is_empty() && !exe.is_empty() && !sv.exe.eq_ignore_ascii_case(exe) { return false; }
    if !sv.usuario.is_empty() && !usuario.is_empty() && !sv.usuario.eq_ignore_ascii_case(usuario) { return false; }
    true
}

fn medir_servicios(sistema: &System, usuarios: &Users, bd: &rusqlite::Connection,
                   servicios: &[ServicioMonitorizado], fecha: &str) -> serde_json::Value {
    let mut salida = Vec::new();
    for sv in servicios {
        let (mut cpu, mut ram_mb, mut instancias) = (0.0f64, 0.0f64, 0i64);
        for pr in sistema.processes().values().filter(|pr| pr.thread_kind().is_none()) {
            let nombre = pr.name().to_string_lossy().to_string();
            let exe = pr.exe().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
            let usuario = usuario_de(usuarios, pr);
            if coincide(sv, &nombre, &exe, &usuario) {
                cpu += pr.cpu_usage() as f64;
                ram_mb += pr.memory() as f64 / 1048576.0;
                instancias += 1;
            }
        }
        let estado = if instancias > 0 { "activo" } else { "detenido" };
        let cpu = (cpu * 10.0).round() / 10.0;
        let ram_mb = (ram_mb * 10.0).round() / 10.0;
        let _ = bd.execute(
            "INSERT INTO servicios_historico (servicio_id, fecha, cpu, ram_mb, instancias, estado) VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![sv.id, fecha, cpu, ram_mb, instancias, estado]);
        salida.push(serde_json::json!({
            "id": sv.id, "nombre": sv.nombre, "exe": sv.exe, "usuario": sv.usuario,
            "estado": estado, "cpu": cpu, "ram_mb": ram_mb,
            "instancias": instancias
        }));
    }
    serde_json::Value::Array(salida)
}

async fn ejecutar_agente() {
    // Relevo: solo una versión manda. Si otra más nueva reclama el
    // puesto, esta se retira a esperar y retoma si la nueva deja de
    // latir (rollback).
    loop {
        esperar_turno().await;
        ejecutar_activo().await;
        println!("Otra versión ha tomado el relevo. Quedando en espera.");
    }
}

async fn ejecutar_activo() {
    let servidor = std::env::var("FARANT_SERVIDOR").unwrap_or_else(|_| SERVIDOR_DEFECTO.into());
    let cliente = reqwest::Client::new();

    // 1) Configuración: si ya hay token definitivo, usarlo; si no, registrarse
    //    con el token que venga como argumento o en FARANT_TOKEN_REGISTRO.
    let cfg = match leer_config() {
        Some(cfg) => cfg,
        None => {
            let guardado = leer_registro();
            let servidor = guardado.as_ref().map(|r| r.servidor.clone()).unwrap_or(servidor);
            let token_registro = token_registro_disponible()
                .or_else(|| guardado.map(|r| r.token_registro))
                .unwrap_or_else(|| {
                    eprintln!("Uso: farant-agent <token-de-registro>");
                    std::process::exit(2);
                });
            println!("Conectando el agente con {servidor}…");
            match registrar(&cliente, &servidor, &token_registro).await {
                Ok(cfg) => {
                    guardar_config(&cfg);
                    let _ = std::fs::remove_file(ruta_registro());
                    println!("Servidor configurado. Token definitivo guardado en {}", ruta_config().display());
                    cfg
                }
                Err(e) => { eprintln!("Error de registro: {e}"); std::process::exit(1); }
            }
        }
    };

    // 2) Petición HTTPS persistente de escucha: siempre hay una petición
    //    abierta al centro esperando comandos (símil Socket.IO en modo
    //    polling). Los comandos llegan al bucle principal por un canal.
    let (tx_comandos, mut rx_comandos) =
        tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let escucha = {
        let cfg_escucha = cfg.clone();
        tokio::spawn(async move { escucha_persistente(cfg_escucha, tx_comandos).await })
    };

    // 3) Bucle de monitorización cada 10 segundos. Los servicios a
    //    monitorizar se recuerdan en el SQLite local entre reinicios.
    let bd = abrir_bd();
    let mut servicios = cargar_servicios(&bd);
    let mut aplicaciones = aplicaciones_activas(&bd);
    if !servicios.is_empty() {
        println!("Recordados {} servicios a monitorizar desde el histórico local.", servicios.len());
    }
    let mut sistema = System::new_all();
    let usuarios = Users::new_with_refreshed_list();
    let discos = Disks::new_with_refreshed_list();
    sistema.refresh_cpu_usage();
    sistema.refresh_processes(ProcessesToUpdate::All, true);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    println!("Farant Agent {VERSION} en marcha. Escucha persistente activa; enviando consumos cada 10 segundos.");
    let mut intervalo = tokio::time::interval(std::time::Duration::from_secs(10));
    let mut latido = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = latido.tick() => {
                if !sigo_activo() {
                    escucha.abort();
                    return;
                }
            }
            _ = intervalo.tick() => {
                enviar_metricas(&cliente, &cfg, &bd, &mut sistema, &usuarios, &discos,
                                &mut servicios, &mut aplicaciones).await;
            }
            Some(comando) = rx_comandos.recv() => {
                procesar_comando(&cliente, &cfg, &bd, &mut sistema, &usuarios, &discos,
                                 &mut servicios, &mut aplicaciones, &comando).await;
            }
        }
    }
}

// Mantiene siempre abierta la petición de escucha: el centro la retiene
// hasta 55 s o hasta que haya un comando. Al responder, reconecta al
// instante; solo espera si hay un error de red o rechazo.
async fn escucha_persistente(cfg: Config,
                             tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>) {
    let cliente = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(75))
        .build().unwrap_or_else(|_| reqwest::Client::new());
    loop {
        println!("Petición persistente de escucha abierta con el centro.");
        let envio = cliente.post(format!("{}/api/agente/escucha", cfg.servidor))
            .json(&serde_json::json!({ "token": cfg.token, "version": VERSION }))
            .send().await;
        match envio {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(datos) = resp.json::<serde_json::Value>().await {
                    if let Some(comandos) = datos.get("comandos").and_then(|c| c.as_array()) {
                        for comando in comandos {
                            let _ = tx.send(comando.clone());
                        }
                    }
                }
                // Reconexión inmediata, sin espera.
            }
            Ok(resp) => {
                eprintln!("La escucha persistente fue rechazada ({}). Reintentando…", resp.status());
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            }
            Err(e) => {
                eprintln!("Escucha persistente interrumpida: {e}. Reintentando…");
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        }
    }
}

async fn procesar_comando(cliente: &reqwest::Client, cfg: &Config, bd: &rusqlite::Connection,
                          sistema: &mut System, usuarios: &Users, discos: &Disks,
                          servicios: &mut Vec<ServicioMonitorizado>,
                          aplicaciones: &mut bool,
                          comando: &serde_json::Value) {
    match comando.get("tipo").and_then(|t| t.as_str()) {
        Some("list_processes") => {
            // Task: lista de procesos en ejecución. Se responde en
            // cuanto está, por /api/agente/task/respuesta con el
            // task_id, y el centro la entrega a la petición API que
            // estaba esperando. Sin sondeo.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let t0 = std::time::Instant::now();
                sistema.refresh_cpu_usage();
                sistema.refresh_processes(ProcessesToUpdate::All, true);
                let procesos = listar_procesos(sistema, usuarios);
                println!("Task list_processes {task_id}: respondiendo con {} procesos en {} ms.",
                    procesos.as_array().map(|a| a.len()).unwrap_or(0), t0.elapsed().as_millis());
                let _ = cliente.post(format!("{}/api/agente/task/respuesta", cfg.servidor))
                    .json(&serde_json::json!({
                        "token": cfg.token, "task_id": task_id, "resultado": procesos
                    })).send().await;
            }
        }
        Some("list_services") => {
            // Task: lista de servicios del sistema operativo. Igual
            // que list_processes: respuesta inmediata con task_id.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let t0 = std::time::Instant::now();
                let servicios = listar_servicios_sistema();
                println!("Task list_services {task_id}: respondiendo con {} servicios en {} ms.",
                    servicios.as_array().map(|a| a.len()).unwrap_or(0), t0.elapsed().as_millis());
                let _ = cliente.post(format!("{}/api/agente/task/respuesta", cfg.servidor))
                    .json(&serde_json::json!({
                        "token": cfg.token, "task_id": task_id, "resultado": servicios
                    })).send().await;
            }
        }
        Some("monitoring_history") => {
            // Task: histórico de la última hora desde el SQLite local,
            // compactado a un punto por minuto: valor = media del
            // minuto y maximo = pico dentro de ese minuto, para que
            // la web marque outliers sin traer los puntos de 10 s.
            // Se responde de forma asíncrona con
            // el mismo task_id para que el centro lo conecte con la
            // petición API del usuario que lo pidió.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let minutos = comando.get("minutos").and_then(|m| m.as_i64()).unwrap_or(60);
                let desde = (chrono::Utc::now()
                    - chrono::Duration::minutes(minutos)).to_rfc3339();
                let mut series = serde_json::json!({"cpu": [], "ram": [], "disco": []});
                if let Ok(mut stmt) = bd.prepare(
                    "SELECT substr(fecha,1,16) AS minuto, avg(cpu), max(cpu), \
                     avg(ram), max(ram), avg(disco), max(disco) FROM metricas \
                     WHERE fecha >= ?1 GROUP BY minuto ORDER BY minuto") {
                    if let Ok(filas) = stmt.query_map(rusqlite::params![desde], |f| {
                        Ok((f.get::<_, String>(0)?, f.get::<_, f64>(1)?,
                            f.get::<_, f64>(2)?, f.get::<_, f64>(3)?,
                            f.get::<_, f64>(4)?, f.get::<_, f64>(5)?,
                            f.get::<_, f64>(6)?))
                    }) {
                        for fila in filas.flatten() {
                            let (fecha, cpu, cpu_max, ram, ram_max, disco, disco_max) = fila;
                            let redondea = |v: f64| (v * 10.0).round() / 10.0;
                            series["cpu"].as_array_mut().unwrap()
                                .push(serde_json::json!({"fecha": fecha, "valor": redondea(cpu), "maximo": redondea(cpu_max)}));
                            series["ram"].as_array_mut().unwrap()
                                .push(serde_json::json!({"fecha": fecha, "valor": redondea(ram), "maximo": redondea(ram_max)}));
                            series["disco"].as_array_mut().unwrap()
                                .push(serde_json::json!({"fecha": fecha, "valor": redondea(disco), "maximo": redondea(disco_max)}));
                        }
                    }
                }
                println!("Task monitoring_history {task_id}: respondiendo con el histórico de {minutos} minutos.");
                let _ = cliente.post(format!("{}/api/agente/task/respuesta", cfg.servidor))
                    .json(&serde_json::json!({
                        "token": cfg.token, "task_id": task_id, "resultado": series
                    })).send().await;
            }
        }
        Some("service_history") => {
            // Task: histórico de un servicio de la última hora desde
            // el SQLite local, compactado a un punto por minuto:
            // valor = media del minuto y maximo = pico dentro de ese
            // minuto, igual que monitoring_history. Solo se trae al
            // abrir el detalle, no en cada ciclo de métricas.
            if let (Some(task_id), Some(servicio_id)) = (
                comando.get("task_id").and_then(|t| t.as_str()),
                comando.get("servicio_id").and_then(|t| t.as_str()),
            ) {
                let minutos = comando.get("minutos").and_then(|m| m.as_i64()).unwrap_or(60);
                let desde = (chrono::Utc::now()
                    - chrono::Duration::minutes(minutos)).to_rfc3339();
                let mut series = serde_json::json!({"cpu": [], "ram": []});
                if let Ok(mut stmt) = bd.prepare(
                    "SELECT substr(fecha,1,16) AS minuto, avg(cpu), max(cpu), \
                     avg(ram_mb), max(ram_mb) FROM servicios_historico \
                     WHERE servicio_id=?1 AND fecha >= ?2 \
                     GROUP BY minuto ORDER BY minuto") {
                    if let Ok(filas) = stmt.query_map(rusqlite::params![servicio_id, desde], |f| {
                        Ok((f.get::<_, String>(0)?, f.get::<_, f64>(1)?,
                            f.get::<_, f64>(2)?, f.get::<_, f64>(3)?,
                            f.get::<_, f64>(4)?))
                    }) {
                        for fila in filas.flatten() {
                            let (fecha, cpu, cpu_max, ram, ram_max) = fila;
                            let redondea = |v: f64| (v * 10.0).round() / 10.0;
                            series["cpu"].as_array_mut().unwrap()
                                .push(serde_json::json!({"fecha": fecha, "valor": redondea(cpu), "maximo": redondea(cpu_max)}));
                            series["ram"].as_array_mut().unwrap()
                                .push(serde_json::json!({"fecha": fecha, "valor": redondea(ram), "maximo": redondea(ram_max)}));
                        }
                    }
                }
                println!("Task service_history {task_id}: respondiendo con el histórico de {minutos} minutos del servicio {servicio_id}.");
                let _ = cliente.post(format!("{}/api/agente/task/respuesta", cfg.servidor))
                    .json(&serde_json::json!({
                        "token": cfg.token, "task_id": task_id, "resultado": series
                    })).send().await;
            }
        }
        Some("monitorizar_aplicaciones") => {
            let activas = comando.get("activas").and_then(|v| v.as_bool()).unwrap_or(false);
            if activas != *aplicaciones {
                guardar_aplicaciones_activas(bd, activas);
                *aplicaciones = activas;
            }
        }
        Some("monitorizar_procesos") => {
            if let Some(lista) = comando.get("servicios") {
                if let Ok(nuevos) = serde_json::from_value::<Vec<ServicioMonitorizado>>(lista.clone()) {
                    if nuevos != *servicios {
                        guardar_servicios(bd, &nuevos);
                        *servicios = nuevos;
                    }
                }
            }
        }
        _ => {}
    }
}

async fn enviar_metricas(cliente: &reqwest::Client, cfg: &Config, bd: &rusqlite::Connection,
                         sistema: &mut System, usuarios: &Users, discos: &Disks,
                         servicios: &mut Vec<ServicioMonitorizado>,
                         aplicaciones: &mut bool) {
    let (cpu, ram, disco) = medir(sistema, discos);
    sistema.refresh_processes(ProcessesToUpdate::All, true);
    let fecha = chrono::Utc::now().to_rfc3339();
    let _ = bd.execute(
        "INSERT INTO metricas (fecha, cpu, ram, disco) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![fecha, cpu, ram, disco],
    );
    let datos_servicios = medir_servicios(sistema, usuarios, bd, servicios, &fecha);
    let mut cuerpo = serde_json::json!({
        "token": cfg.token,
        "version": VERSION,
        "metricas": { "cpu": (cpu * 10.0).round() / 10.0,
                      "ram": (ram * 10.0).round() / 10.0,
                      "disco": (disco * 10.0).round() / 10.0 },
        "servicios": datos_servicios
    });
    // Con aplicaciones monitorizadas, cada ciclo viaja la lista
    // completa de procesos y la de servicios del sistema; el backend
    // hace la correlación y detecta discrepancias entre ambos.
    if *aplicaciones {
        cuerpo["procesos"] = listar_procesos(sistema, usuarios);
        cuerpo["servicios_sistema"] = listar_servicios_sistema();
    }
    let envio = cliente.post(format!("{}/api/agente/polling", cfg.servidor))
        .json(&cuerpo).send().await;
    match envio {
        Ok(resp) if resp.status().is_success() => {
            println!("{fecha} CPU {cpu:.1}% RAM {ram:.1}% Disco {disco:.1}%");
            // Compatibilidad: si el centro entrega comandos en la
            // respuesta de datos (agente sin escucha), se procesan igual.
            if let Ok(datos) = resp.json::<serde_json::Value>().await {
                if let Some(comandos) = datos.get("comandos").and_then(|c| c.as_array()) {
                    for comando in comandos.clone() {
                        if comando.get("tipo").and_then(|t| t.as_str()) == Some("monitorizar_aplicaciones") {
                            let activas = comando.get("activas").and_then(|v| v.as_bool()).unwrap_or(false);
                            if activas != *aplicaciones {
                                guardar_aplicaciones_activas(bd, activas);
                                *aplicaciones = activas;
                            }
                        }
                        if comando.get("tipo").and_then(|t| t.as_str()) == Some("monitorizar_procesos") {
                            if let Some(lista) = comando.get("servicios") {
                                if let Ok(nuevos) = serde_json::from_value::<Vec<ServicioMonitorizado>>(lista.clone()) {
                                    if nuevos != *servicios {
                                        guardar_servicios(bd, &nuevos);
                                        *servicios = nuevos;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(resp) => eprintln!("El centro respondió {}", resp.status()),
        Err(e) => eprintln!("Sin conexión con el centro: {e}"),
    }
}

#[cfg(test)]
mod pruebas {
    use super::version_mayor;
    #[test]
    fn comparar_versiones() {
        assert!(version_mayor("0.5.8", "0.5.7"));
        assert!(version_mayor("0.6.0", "0.5.9"));
        assert!(version_mayor("1.0.0", "0.9.9"));
        assert!(!version_mayor("0.5.7", "0.5.8"));
        assert!(!version_mayor("0.5.8", "0.5.8"));
    }
}
