// Agente de Farant: se conecta con el token de registro firmado y espera
// a que el usuario configure el servidor en el panel; entonces recibe el
// token definitivo, lo guarda y abre UNA conexión HTTPS persistente
// bidireccional: por ella suben los consumos cada 10 segundos y las
// respuestas de tasks, y bajan los comandos. Sin polling.
// El histórico se guarda en un SQLite local. Windows y Linux.
mod bd;
mod comprobaciones;
mod conexion_remota;
mod docker;
mod pm2;
mod puntos;
mod puntos_api;
mod puntos_extra;
mod herramientas;
mod log;
mod logs;
mod ssh;
mod scripts;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use sysinfo::{Disks, Networks, ProcessesToUpdate, System, Users};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SERVIDOR_DEFECTO: &str = "https://farant.es";

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    servidor: String,
    token: String,
}


/// Rango de histórico pedido por el centro, en minutos; 0 = todo
/// lo guardado (plan de pago, sin límite). El centro ya recorta al
/// plan (Gratis: 1 semana); aquí solo se sanea el valor.
fn minutos_historico(comando: &serde_json::Value) -> i64 {
    comando.get("minutos").and_then(|m| m.as_i64()).unwrap_or(60).clamp(0, 5_256_000)
}

/// Ancho de cubo (segundos) según el rango: un punto por minuto en
/// la última hora y cubos más anchos al crecer el rango, para que
/// la respuesta no explote (1 semana = 168 puntos por hora, etc.).
fn cubo_historico(minutos: i64) -> i64 {
    match minutos {
        0 => 86_400,
        m if m <= 120 => 60,
        m if m <= 1_440 => 600,
        m if m <= 10_080 => 3_600,
        m if m <= 43_200 => 21_600,
        _ => 86_400,
    }
}

/// Fecha desde la que se trae el histórico (RFC3339); con 0, todo.
fn desde_historico(minutos: i64) -> String {
    if minutos == 0 {
        "1970-01-01T00:00:00+00:00".to_string()
    } else {
        (chrono::Utc::now() - chrono::Duration::minutes(minutos)).to_rfc3339()
    }
}

/// Rango de histórico pedido por el centro: desde/hasta en
/// segundos Unix si vienen (filtro por fecha y hora de la web) y
/// si no, los minutos hacia atrás de siempre. Devuelve
/// (desde, hasta) en RFC3339 y el ancho en minutos para el cubo
/// (0 = todo lo guardado).
fn rango_historico(comando: &serde_json::Value) -> (String, String, i64) {
    let ahora = chrono::Utc::now();
    let a_fecha = |segundos: i64| chrono::DateTime::from_timestamp(segundos, 0)
        .map(|f| f.to_rfc3339())
        .unwrap_or_else(|| ahora.to_rfc3339());
    match (comando.get("desde").and_then(|v| v.as_i64()),
           comando.get("hasta").and_then(|v| v.as_i64())) {
        (Some(desde), Some(hasta)) => {
            let hasta = hasta.min(ahora.timestamp());
            let desde = desde.max(0).min(hasta);
            let minutos = if desde == 0 { 0 } else { ((hasta - desde) / 60).max(1) };
            (a_fecha(desde), a_fecha(hasta), minutos)
        }
        _ => {
            let minutos = minutos_historico(comando);
            (desde_historico(minutos), ahora.to_rfc3339(), minutos)
        }
    }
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

fn guardar_registro(servidor: &str, token_registro: &str) -> Result<(), String> {
    // El error se propaga: si el token no queda guardado, instalar
    // el servicio solo crearía un servicio que nunca se registra.
    std::fs::create_dir_all(carpeta_datos())
        .map_err(|e| format!("no se pudo crear {}: {e}", carpeta_datos().display()))?;
    let datos = ConfigRegistro { servidor: servidor.to_string(), token_registro: token_registro.to_string() };
    std::fs::write(ruta_registro(), serde_json::to_string_pretty(&datos).unwrap())
        .map_err(|e| format!("no se pudo guardar el token de registro en {}: {e}",
                             ruta_registro().display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(ruta_registro(), std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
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
    comprobaciones::fijar_ruta_bd(ruta_bd());
    let bd = rusqlite::Connection::open(ruta_bd()).expect("no se pudo abrir el histórico local");
    // Dos versiones pueden correr a la vez escribiendo el mismo
    // histórico: WAL y espera ante bloqueos para que ninguna pierda
    // datos por la otra.
    let _ = bd.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;");
    crear_tablas(&bd);
    // El histórico guarda también las credenciales de los recursos
    // de base de datos: solo el dueño puede leerlo.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // También el WAL/SHM: el WAL puede llevar páginas con las
        // credenciales recién guardadas.
        for sufijo in ["", "-wal", "-shm"] {
            let ruta = format!("{}{sufijo}", ruta_bd().display());
            let _ = std::fs::set_permissions(&ruta,
                std::fs::Permissions::from_mode(0o600));
        }
    }
    bd
}

/// Crea las tablas locales si no existen. Separado de abrir_bd para
/// poder probar la lógica de monitorizados con SQLite en memoria.
fn crear_tablas(bd: &rusqlite::Connection) {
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
        CREATE TABLE IF NOT EXISTS aplicaciones_monitorizadas (
            id TEXT PRIMARY KEY,
            nombre TEXT NOT NULL,
            configuracion TEXT NOT NULL DEFAULT '{}'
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
        CREATE TABLE IF NOT EXISTS alias_local (
            servicio_id TEXT PRIMARY KEY,
            alias TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS logs_local (
            servicio_id TEXT PRIMARY KEY,
            ubicacion TEXT NOT NULL DEFAULT '',
            activo INTEGER NOT NULL DEFAULT 0,
            inicios_sesion INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS logs_monitorizados (
            id TEXT PRIMARY KEY,
            tipo TEXT NOT NULL DEFAULT 'fichero',
            ubicacion TEXT NOT NULL DEFAULT '',
            servicio_id TEXT,
            nombre_servicio TEXT NOT NULL DEFAULT '',
            programacion_tipo TEXT NOT NULL DEFAULT 'ciclo',
            intervalo_seg INTEGER NOT NULL DEFAULT 300,
            ultima_ejecucion TEXT,
            creado_en TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS logs_bloques (
            id TEXT PRIMARY KEY,
            monitor_id TEXT NOT NULL,
            nombre TEXT NOT NULL DEFAULT '',
            texto TEXT NOT NULL DEFAULT '',
            es_regexp INTEGER NOT NULL DEFAULT 0,
            accion TEXT NOT NULL DEFAULT 'alertar',
            contador INTEGER NOT NULL DEFAULT 0,
            ultimo_evento INTEGER NOT NULL DEFAULT 0,
            ultimo_evento_en TEXT,
            coincidencias_ultimo INTEGER NOT NULL DEFAULT 0,
            creado_en TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS logs_posiciones (
            monitor_id TEXT NOT NULL,
            ruta TEXT NOT NULL,
            identidad TEXT NOT NULL DEFAULT '',
            desplazamiento INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (monitor_id, ruta)
        );
        CREATE TABLE IF NOT EXISTS discos_historico (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            fecha TEXT NOT NULL,
            montaje TEXT NOT NULL,
            nombre TEXT NOT NULL DEFAULT '',
            uso REAL NOT NULL,
            total_bytes INTEGER NOT NULL,
            libre_bytes INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_discos_historico ON discos_historico(montaje, fecha);
        CREATE TABLE IF NOT EXISTS configuracion_local (
            clave TEXT PRIMARY KEY,
            valor TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS recursos_bd (
            id TEXT PRIMARY KEY,
            nombre TEXT NOT NULL DEFAULT '',
            tipo TEXT NOT NULL,
            host TEXT NOT NULL DEFAULT '',
            puerto INTEGER,
            usuario TEXT NOT NULL DEFAULT '',
            contrasena TEXT NOT NULL DEFAULT '',
            base_datos TEXT NOT NULL DEFAULT '',
            ruta TEXT NOT NULL DEFAULT '',
            creado_en TEXT NOT NULL,
            actualizado_en TEXT NOT NULL
        );",
    ).expect("no se pudo crear la tabla de métricas");
    // Columna de inicios de sesión SSH en bases ya creadas.
    let tiene_columna = bd.prepare("PRAGMA table_info(logs_local)")
        .and_then(|mut stmt| stmt.query_map([], |f| f.get::<_, String>(1))
            .map(|filas| filas.flatten().any(|c| c == "inicios_sesion")))
        .unwrap_or(false);
    if !tiene_columna {
        let _ = bd.execute(
            "ALTER TABLE logs_local ADD COLUMN inicios_sesion INTEGER NOT NULL DEFAULT 0",
            []);
    }
    // Comprobaciones periódicas y queries SELECT programadas:
    // su configuración y la query viven solo en este SQLite.
    comprobaciones::crear_tablas(bd);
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
/// IPs locales (internas) del equipo: direcciones de sus interfaces
/// sin loopback ni link-local. Viajan al centro para mostrarlas en
/// los detalles del servidor junto a la IP pública.
fn ips_locales() -> Vec<String> {
    let redes = Networks::new_with_refreshed_list();
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    for (_, datos) in redes.iter() {
        for red in datos.ip_networks() {
            let ip = red.addr;
            let descartar = ip.is_loopback() || ip.is_unspecified()
                || ip.is_multicast()
                || match ip {
                    std::net::IpAddr::V4(v4) => v4.is_link_local(),
                    std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
                };
            if !descartar && !ips.contains(&ip) { ips.push(ip); }
        }
    }
    // IPv4 primero: es la interna que se busca de un vistazo.
    ips.sort_by_key(|ip| ip.is_ipv6());
    ips.truncate(16);
    ips.iter().map(|ip| ip.to_string()).collect()
}

async fn registrar(cliente: &reqwest::Client, servidor: &str, token_registro: &str) -> Result<Config, String> {
    let hostname = System::host_name().unwrap_or_else(|| "sin-nombre".into());
    let so = format!("{} {}", System::name().unwrap_or_default(), System::os_version().unwrap_or_default());
    let mut avisado = false;
    let mut rechazos_auth: u64 = 0;
    loop {
        let resp = cliente.post(format!("{servidor}/api/agente/registro"))
            .json(&serde_json::json!({
                "token": token_registro,
                "hostname": hostname,
                "sistema_operativo": so.trim(),
                "version": VERSION,
                "ips_locales": ips_locales()
            }))
            .send().await;
        match resp {
            Ok(resp) if resp.status().is_success() => {
                let datos: RespuestaRegistro = match resp.json().await {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("Respuesta de registro no válida: {e}. Reintentando en 10 s…");
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                        continue;
                    }
                };
                if let Some(token) = datos.token {
                    return Ok(Config { servidor: servidor.to_string(), token });
                }
                if !avisado {
                    println!("Conectado. Esperando a que configures el servidor en el panel de Farant…");
                    avisado = true;
                }
            }
            // Nunca parar: si el centro se reinicia o rechaza un
            // momento, se reintenta cada 10 s hasta conectar. Un
            // 401/403 sostenido (token de registro caducado, ya
            // usado o revocado) se avisa en claro la primera vez y
            // luego cada ~5 min, sin llenar el log cada 10 s.
            Ok(resp) => {
                let codigo = resp.status();
                if codigo.as_u16() == 401 || codigo.as_u16() == 403 {
                    rechazos_auth += 1;
                    if rechazos_auth == 1 || rechazos_auth % 30 == 0 {
                        eprintln!("ERROR: el centro rechaza el token de registro ({codigo}, intento {rechazos_auth}). El token puede haber caducado, haberse usado ya o estar revocado: genera un enlace de instalación nuevo en Farant y vuelve a ejecutar el instalador. Se sigue reintentando cada 10 s.");
                    }
                } else {
                    rechazos_auth = 0;
                    eprintln!("El centro rechazó el registro ({codigo}). Reintentando en 10 s…");
                }
            }
            Err(e) => {
                rechazos_auth = 0;
                eprintln!("Sin conexión con el centro: {e}. Reintentando en 10 s…");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}

struct DiscoMedido {
    montaje: String,
    nombre: String,
    sistema_archivos: String,
    total_bytes: u64,
    libre_bytes: u64,
    uso: f32,
}

/// Lista todos los discos/volúmenes reales del equipo: en Windows
/// cada unidad (C:\\, D:\\...), en Linux cada sistema de archivos
/// montado, sin pseudo-sistemas (tmpfs, proc, sysfs...) ni montajes
/// duplicados del mismo dispositivo.
fn listar_discos(discos: &mut Disks) -> Vec<DiscoMedido> {
    discos.refresh(true);
    const PSEUDO: &[&str] = &["tmpfs", "devtmpfs", "proc", "sysfs", "cgroup",
        "cgroup2", "devpts", "mqueue", "shm", "overlay", "squashfs", "ramfs",
        "autofs", "binfmt_misc", "debugfs", "tracefs", "securityfs", "pstore",
        "efivarfs", "fusectl", "configfs", "hugetlbfs", "nsfs", "selinuxfs", "bpf", "erofs"];
    let mut resultado: Vec<DiscoMedido> = Vec::new();
    for disco in discos.list() {
        let total = disco.total_space();
        if total == 0 { continue; }
        let fs = disco.file_system().to_string_lossy().to_lowercase();
        if PSEUDO.contains(&fs.as_str()) { continue; }
        let montaje = disco.mount_point().to_string_lossy().to_string();
        if montaje.starts_with("/proc") || montaje.starts_with("/sys")
            || montaje.starts_with("/dev") || montaje.starts_with("/run") {
            continue;
        }
        let nombre = disco.name().to_string_lossy().to_string();
        // Mismo dispositivo montado dos veces (bind mounts): quedarse
        // con el montaje más representativo (/, /home, /mnt...).
        let rango = |m: &str| if m == "/" { 0 }
            else if m.starts_with("/home") { 1 }
            else if m.starts_with("/mnt") || m.starts_with("/media") { 2 }
            else { 3 };
        if let Some(previo) = resultado.iter_mut()
            .find(|d| d.nombre == nombre && d.total_bytes == total && !nombre.is_empty()) {
            if (rango(&montaje), montaje.len()) < (rango(&previo.montaje), previo.montaje.len()) {
                previo.montaje = montaje;
            }
            continue;
        }
        if resultado.iter().any(|d| d.montaje == montaje) { continue; }
        let libre = disco.available_space();
        resultado.push(DiscoMedido {
            montaje,
            nombre,
            sistema_archivos: disco.file_system().to_string_lossy().to_string(),
            total_bytes: total,
            libre_bytes: libre,
            uso: (total.saturating_sub(libre)) as f32 * 100.0 / total as f32,
        });
    }
    // El disco del sistema primero (C:\\ o /), el resto por montaje.
    resultado.sort_by(|a, b| {
        let sistema = |m: &str| !(m == "/" || m.eq_ignore_ascii_case("C:\\"));
        sistema(&a.montaje).cmp(&sistema(&b.montaje))
            .then(a.montaje.cmp(&b.montaje))
    });
    resultado
}

fn medir(sistema: &mut System, discos: &mut Disks) -> (f32, f32, f32, Vec<DiscoMedido>) {
    sistema.refresh_cpu_usage();
    sistema.refresh_memory();
    let cpu = sistema.global_cpu_usage();
    let ram = if sistema.total_memory() > 0 {
        sistema.used_memory() as f32 * 100.0 / sistema.total_memory() as f32
    } else { 0.0 };
    let lista = listar_discos(discos);
    // Agregado de todos los discos, como hasta ahora, para
    // compatibilidad con lo que ya muestra ese único valor.
    let total: u64 = lista.iter().map(|d| d.total_bytes).sum();
    let libre: u64 = lista.iter().map(|d| d.libre_bytes).sum();
    let disco = if total > 0 { (total - libre) as f32 * 100.0 / total as f32 } else { 0.0 };
    (cpu, ram, disco, lista)
}

#[cfg(windows)]
fn instalar_servicio_windows() {
    // Doble clic: crear el servicio FarantAgent-<version> apuntando a
    // ESTE ejecutable, donde el usuario lo puso, arrancarlo y cerrarse.
    // Nunca se copia a otra carpeta: el usuario decide dónde vive el
    // agente y puede ver/borrar cada versión ahí. El servicio antiguo
    // sin versión se para y se borra (migración); otros servicios
    // versionados se quedan corriendo: cada versión funciona
    // independiente y el centro prioriza la más alta.
    let destino = std::env::current_exe().expect("ruta del ejecutable");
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
    // --uninstall: parar y borrar solo el servicio de esta versión
    // (FarantAgent-<version>); las demás versiones conviven y no se
    // tocan. La configuración y el histórico local se conservan.
    let nombres: Vec<String> = vec![format!("FarantAgent-{VERSION}")];
    for nombre in &nombres {
        // Si el servicio ya no existe, ya está desinstalado: éxito,
        // para que quien nos llamó pueda borrar el ejecutable.
        let consulta = std::process::Command::new("sc.exe").args(["query", nombre]).output();
        if !matches!(&consulta, Ok(s) if s.status.success()) {
            println!("No había servicio {nombre} instalado. Nada que desinstalar.");
            continue;
        }
        let _ = std::process::Command::new("sc.exe").args(["stop", nombre]).output();
        // sc stop es asíncrono: esperar a que el proceso del servicio
        // salga de verdad. Si no, su ejecutable sigue bloqueado y al
        // intentar borrarlo queda como residuo.
        for _ in 0..60 {
            match std::process::Command::new("sc.exe").args(["query", nombre]).output() {
                Ok(s) if s.status.success()
                    && String::from_utf8_lossy(&s.stdout).contains("STOPPED") => break,
                Ok(s) if !s.status.success() => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(500)),
            }
        }
        match std::process::Command::new("sc.exe").args(["delete", nombre]).output() {
            Ok(salida) if salida.status.success() => println!("Servicio {nombre} desinstalado."),
            _ => {
                eprintln!("Sin permisos para borrar {nombre}. Ejecuta el ejecutable como administrador.");
                std::process::exit(1);
            }
        }
    }
    let _ = std::fs::remove_file(carpeta_datos().join("activo.json")); // resto del relevo de 0.5.8
    println!("La configuración y el histórico local se conservan.");
}

#[cfg(not(windows))]
fn desinstalar_servicio_systemd() {
    // --uninstall: parar y borrar solo la unidad de esta versión
    // (farant-agent-<version>); las demás versiones conviven y no se
    // tocan. La configuración y el histórico local se conservan.
    let unidad_propia = format!("farant-agent-{VERSION}.service");
    if !std::path::Path::new(&format!("/etc/systemd/system/{unidad_propia}")).exists() {
        println!("No había servicio farant-agent-{VERSION} instalado. Nada que desinstalar.");
        return;
    }
    let unidades: Vec<String> = vec![unidad_propia];
    for unidad in &unidades {
        let servicio = unidad.trim_end_matches(".service");
        let mut comando = std::process::Command::new("systemctl");
        comando.args(["disable", "--now", servicio]);
        match ejecutar_con_limite(comando, 60) {
            Ok((true, _)) => {}
            Ok((false, texto)) => {
                eprintln!("No se pudo parar {servicio}: {texto}. Ejecuta el ejecutable con sudo.");
                std::process::exit(1);
            }
            Err(e) => { eprintln!("No se pudo ejecutar systemctl: {e}"); std::process::exit(1); }
        }
        if let Err(e) = std::fs::remove_file(format!("/etc/systemd/system/{unidad}")) {
            eprintln!("No se pudo borrar {unidad}: {e}. Ejecuta el ejecutable con sudo.");
            std::process::exit(1);
        }
        println!("Servicio {servicio} desinstalado. Las demás versiones no se han tocado.");
    }
    let mut comando = std::process::Command::new("systemctl");
    comando.arg("daemon-reload");
    let _ = ejecutar_con_limite(comando, 30);
    let _ = std::fs::remove_file(carpeta_datos().join("activo.json")); // resto del relevo de 0.5.8
    println!("La configuración y el histórico local se conservan.");
}

fn main() {
    #[cfg(unix)]
    unsafe { libc::umask(0o077); }
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--desinstalar-todo") {
            desinstalar_todo();
            return;
        }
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
        if args.iter().any(|a| a == "--desinstalar-todo") {
            desinstalar_todo();
            return;
        }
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
        comprobar_instalacion_linux();
        tokio::runtime::Runtime::new().unwrap().block_on(registrar_si_hace_falta());
        instalar_servicio_systemd();
    }
}

/// Contenido de la unidad systemd: ExecStart apunta al ejecutable
/// tal como está, en la carpeta que eligió el usuario. Nunca se
/// copia a /usr/local/bin ni a ninguna otra carpeta.
#[cfg(not(windows))]
fn unidad_systemd(exe: &std::path::Path) -> String {
    // systemd: comillas para rutas con espacios, %% para que un %
    // literal no se interprete como especificador.
    let ruta = exe.to_string_lossy().replace('%', "%%").replace('"', "\\\"");
    format!(
        "[Unit]\nDescription=Farant Agent {VERSION}\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nExecStart=\"{ruta}\" --servicio\nRestart=always\nRestartSec=5\n\n[Install]\nWantedBy=multi-user.target\n")
}

/// Comprobaciones previas a instalar en Linux, con error claro
/// antes de tocar nada: root (el servicio y /etc/farant lo
/// necesitan) y systemd en marcha. Avisos sin bloquear: ejecutable
/// en /tmp (se limpia al reiniciar y el servicio quedaría roto) o
/// en un sistema de archivos noexec. Nunca se mueve el ejecutable:
/// se instala donde el usuario lo puso, como siempre.
#[cfg(not(windows))]
fn comprobar_instalacion_linux() {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("farant-agent"));
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("ERROR: el instalador de Farant necesita permisos de root para crear el servicio y guardar la configuración en {}. Ejecútalo con sudo:\n sudo {}",
                  carpeta_datos().display(), exe.display());
        std::process::exit(1);
    }
    // systemd en marcha deja /run/systemd/system; sin eso (contenedor,
    // WSL sin systemd, otro init) systemctl no puede crear el servicio.
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        eprintln!("ERROR: no se detecta systemd en marcha en esta máquina, y el agente de Farant se instala como servicio systemd en Linux. Si es un contenedor o WSL, activa systemd o instala el agente en la máquina anfitriona.");
        std::process::exit(1);
    }
    if exe.starts_with("/tmp") || exe.starts_with("/var/tmp") {
        eprintln!("AVISO: el ejecutable está en {}, una carpeta temporal que se limpia al reiniciar: el servicio quedaría apuntando a un fichero que ya no existe. Mueve el ejecutable a una carpeta estable (por ejemplo /opt/farant o tu carpeta personal) y vuelve a ejecutarlo desde ahí; el servicio se instala donde tú lo pongas.",
                  exe.display());
    }
    if !exe.exists() {
        eprintln!("AVISO: el ejecutable {} ya no existe en esa ruta (¿se borró tras arrancar?): el servicio no podrá arrancar hasta que el fichero vuelva a estar ahí.",
                  exe.display());
    } else if montaje_noexec(&exe) {
        eprintln!("AVISO: {} está en un sistema de archivos montado con noexec: systemd no podrá ejecutar el agente desde ahí. Mueve el ejecutable a una carpeta normal y vuelve a ejecutarlo desde ahí.", exe.display());
    }
}

/// ¿La ruta cae en un montaje noexec? Se mira /proc/mounts y manda
/// el punto de montaje más largo que sea prefijo de la ruta.
#[cfg(not(windows))]
fn montaje_noexec(ruta: &std::path::Path) -> bool {
    let Ok(montajes) = std::fs::read_to_string("/proc/mounts") else {
        return false;
    };
    let ruta = ruta.canonicalize().unwrap_or_else(|_| ruta.to_path_buf());
    let mut mejor: Option<(usize, bool)> = None;
    for linea in montajes.lines() {
        let campos: Vec<&str> = linea.split_whitespace().collect();
        if campos.len() < 4 { continue; }
        // /proc/mounts escapa espacios como \040, etc.
        let punto = campos[1].replace("\\040", " ")
            .replace("\\011", "\t").replace("\\012", "\n")
            .replace("\\134", "\\");
        if ruta.starts_with(&punto) {
            let noexec = campos[3].split(',').any(|o| o == "noexec");
            if mejor.map(|(largo, _)| punto.len() >= largo).unwrap_or(true) {
                mejor = Some((punto.len(), noexec));
            }
        }
    }
    mejor.map(|(_, noexec)| noexec).unwrap_or(false)
}

#[cfg(not(windows))]
fn instalar_servicio_systemd() {
    let exe = std::env::current_exe().expect("ruta del ejecutable");
    {
        // 0750: el ejecutable descargado lleva el token de registro
        // incrustado, así que no debe poder leerlo cualquier usuario
        // local. El dueño (quien lo descargó) y root (el servicio)
        // siguen pudiendo ejecutarlo y borrarlo.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o750));
    }
    // Migración: fuera la unidad sin versión de antes de 0.5.8. Otras
    // unidades versionadas se quedan corriendo: cada versión funciona
    // independiente y el centro prioriza la más alta.
    let mut comando = std::process::Command::new("systemctl");
    comando.args(["disable", "--now", "farant-agent"]);
    let _ = ejecutar_con_limite(comando, 30);
    let _ = std::fs::remove_file("/etc/systemd/system/farant-agent.service");
    let nombre = nombre_servicio();
    let unidad = unidad_systemd(&exe);
    if let Err(e) = std::fs::write(format!("/etc/systemd/system/{nombre}.service"), unidad) {
        eprintln!("No se pudo crear el servicio: {e}. Ejecútalo con sudo.");
        std::process::exit(1);
    }
    let mut comando = std::process::Command::new("systemctl");
    comando.arg("daemon-reload");
    let _ = ejecutar_con_limite(comando, 30);
    let mut comando = std::process::Command::new("systemctl");
    comando.args(["enable", "--now", &nombre]);
    match ejecutar_con_limite(comando, 60) {
        Ok((true, _)) => {}
        Ok((false, texto)) => {
            eprintln!("El servicio se creó pero no arrancó{}. Revisa: systemctl status {nombre}",
                      if texto.is_empty() { String::new() }
                      else { format!(": {texto}") });
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("El servicio se creó pero systemctl no terminó de arrancarlo: {e}. Revisa: systemctl status {nombre}");
            std::process::exit(1);
        }
    }
    // enable --now puede dar por bueno un proceso que muere al
    // instante (Restart=always lo reintenta en bucle): se comprueba
    // is-active unos segundos y se exige verlo activo dos veces.
    let mut activo_seguido = 0;
    let mut ultimo_estado = String::new();
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mut comando = std::process::Command::new("systemctl");
        comando.args(["is-active", &nombre]);
        match ejecutar_con_limite_completo(comando, 10, 4096) {
            Ok((_, salida, _)) => {
                ultimo_estado = String::from_utf8_lossy(&salida).trim().to_string();
            }
            Err(_) => ultimo_estado = "desconocido".to_string(),
        }
        if ultimo_estado == "active" {
            activo_seguido += 1;
            if activo_seguido >= 2 { break; }
        } else {
            activo_seguido = 0;
            if ultimo_estado == "failed" { break; }
        }
    }
    if activo_seguido >= 2 {
        println!("Servicio {nombre} creado y arrancado. Ya queda corriendo como servicio.");
    } else {
        eprintln!("ERROR: el servicio {nombre} se creó pero no queda en marcha (estado: {ultimo_estado}). Revisa el motivo con: systemctl status {nombre} y journalctl -u {nombre} -n 50");
        std::process::exit(1);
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
    if leer_config().is_some() {
        // Ya hay un servidor configurado en esta máquina: un token
        // nuevo (incrustado en la descarga o por argumento) NO se
        // usa ni sustituye nada. Sin este aviso, reinstalar con el
        // enlace de otro servidor/compartimento parecía funcionar
        // y el agente seguía monitorizando el servidor anterior.
        if token_registro_disponible().is_some() {
            eprintln!("AVISO: esta máquina ya tiene una configuración de Farant guardada ({}), así que el token nuevo de este instalador NO se ha usado: el agente seguirá con el servidor ya configurado. Si querías registrar esta máquina como otro servidor o en otro compartimento, primero desinstala todo el agente (o borra la carpeta {}) y vuelve a ejecutar este instalador.",
                      ruta_config().display(), carpeta_datos().display());
        }
        return;
    }
    // El servicio esperara a la configuracion; aqui solo se deja guardado
    // el token de registro (el ejecutable descargado lleva el token
    // incrustado y el servicio corre con --servicio, sin token).
    let servidor = std::env::var("FARANT_SERVIDOR").unwrap_or_else(|_| SERVIDOR_DEFECTO.into());
    match token_registro_disponible() {
        Some(token) => match guardar_registro(&servidor, &token) {
            Ok(()) => println!("Token de registro guardado. El servicio se conectará y esperará a que configures el servidor en el panel."),
            Err(e) => {
                eprintln!("ERROR: {e}. No se instala el servicio: sin token guardado no podría registrarse. Ejecuta el instalador como administrador (en Linux, con sudo) y vuelve a intentarlo.");
                std::process::exit(1);
            }
        },
        None => eprintln!("AVISO: no hay configuración guardada ni token de registro (ni incrustado en la descarga ni como argumento): el servicio se instala pero no podrá registrarse hasta que ejecutes un instalador descargado desde Farant o pases el token como argumento."),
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
    /// Configuración de log (ubicación y si se lee); vive en
    /// logs_local y se adjunta al cargar/listar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log: Option<logs::LogConfig>,
}

fn cargar_servicios(bd: &rusqlite::Connection) -> Vec<ServicioMonitorizado> {
    let mut stmt = match bd.prepare("SELECT id, nombre, exe, usuario FROM servicios_monitorizados ORDER BY nombre") {
        Ok(s) => s, Err(_) => return Vec::new(),
    };
    let filas = stmt.query_map([], |f| Ok(ServicioMonitorizado {
        id: f.get(0)?, nombre: f.get(1)?, exe: f.get(2)?, usuario: f.get(3)?,
        log: None,
    }));
    let mut lista: Vec<ServicioMonitorizado> = match filas {
        Ok(it) => it.filter_map(|r| r.ok()).collect(), Err(_) => Vec::new() };
    for sv in &mut lista { sv.log = logs::config_de(bd, &sv.id); }
    lista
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

/// Aplicación reconocida a monitorizar. Como los procesos sueltos,
/// la lista vive SOLO aquí, en el SQLite del agente: el centro la
/// recibe en cada ciclo para correlacionarla con los procesos y
/// servicios del sistema, pero no la guarda en su base de datos.
/// La configuración es el JSON tal cual lo manda el centro (lleva,
/// entre otras cosas, el aplicacion_id de la aplicación reconocida).
#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct AplicacionMonitorizada {
    id: String,
    #[serde(default)]
    nombre: String,
    #[serde(default)]
    configuracion: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log: Option<logs::LogConfig>,
}

fn cargar_aplicaciones(bd: &rusqlite::Connection) -> Vec<AplicacionMonitorizada> {
    let mut stmt = match bd.prepare(
        "SELECT id, nombre, configuracion FROM aplicaciones_monitorizadas ORDER BY nombre") {
        Ok(s) => s, Err(_) => return Vec::new(),
    };
    let filas = stmt.query_map([], |f| {
        let configuracion: String = f.get(2)?;
        Ok(AplicacionMonitorizada {
            id: f.get(0)?, nombre: f.get(1)?,
            configuracion: serde_json::from_str(&configuracion)
                .unwrap_or(serde_json::Value::Null),
            log: None,
        })
    });
    let mut lista: Vec<AplicacionMonitorizada> = match filas {
        Ok(it) => it.filter_map(|r| r.ok()).collect(), Err(_) => Vec::new() };
    for app in &mut lista { app.log = logs::config_de(bd, &app.id); }
    lista
}

fn guardar_servicio(bd: &rusqlite::Connection, sv: &ServicioMonitorizado) -> bool {
    let ok = bd.execute(
        "INSERT OR REPLACE INTO servicios_monitorizados (id, nombre, exe, usuario) VALUES (?1,?2,?3,?4)",
        rusqlite::params![sv.id, sv.nombre, sv.exe, sv.usuario]).is_ok();
    if ok {
        if let Some(log) = &sv.log { logs::guardar_config(bd, &sv.id, log); }
    }
    ok
}

fn guardar_aplicacion(bd: &rusqlite::Connection, app: &AplicacionMonitorizada) -> bool {
    let ok = bd.execute(
        "INSERT OR REPLACE INTO aplicaciones_monitorizadas (id, nombre, configuracion) VALUES (?1,?2,?3)",
        rusqlite::params![app.id, app.nombre, app.configuracion.to_string()]).is_ok();
    if ok {
        if let Some(log) = &app.log { logs::guardar_config(bd, &app.id, log); }
    }
    ok
}

/// Id local para cuando el centro manda un monitorizado sin id: la
/// identidad la pone el agente, que es donde vive la lista.
fn generar_id_local() -> String {
    static CONTADOR: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    let n = CONTADOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("local-{nanos:x}-{}-{n}", std::process::id())
}

/// Clave de deduplicación de una aplicación: el aplicacion_id de su
/// configuración, sin distinguir mayúsculas. Sin aplicacion_id no
/// hay clave y solo deduplica el propio id.
fn clave_aplicacion(app: &AplicacionMonitorizada) -> Option<String> {
    match app.configuracion.get("aplicacion_id") {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() =>
            Some(s.trim().to_lowercase()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// Añade procesos y aplicaciones a la lista local, deduplicando:
/// procesos por nombre+exe+usuario sin distinguir mayúsculas y
/// aplicaciones por configuracion.aplicacion_id (y, en ambos casos,
/// por id si ya existía). Guarda en SQLite y actualiza la memoria.
/// Devuelve (procesos añadidos, aplicaciones añadidas).
fn anadir_monitorizados(bd: &rusqlite::Connection,
                        servicios: &mut Vec<ServicioMonitorizado>,
                        aplicaciones: &mut Vec<AplicacionMonitorizada>,
                        procesos: Vec<ServicioMonitorizado>,
                        nuevas: Vec<AplicacionMonitorizada>) -> (usize, usize) {
    let mut anadidos = 0;
    for mut sv in procesos {
        if sv.id.trim().is_empty() { sv.id = generar_id_local(); }
        let ya_esta = servicios.iter().any(|s| s.id == sv.id
                || (s.nombre.to_lowercase() == sv.nombre.to_lowercase()
                    && s.exe.to_lowercase() == sv.exe.to_lowercase()
                    && s.usuario.to_lowercase() == sv.usuario.to_lowercase()))
            || aplicaciones.iter().any(|a| a.id == sv.id);
        if ya_esta { continue; }
        if guardar_servicio(bd, &sv) {
            servicios.push(sv);
            anadidos += 1;
        }
    }
    let mut anadidas = 0;
    for mut app in nuevas {
        if app.id.trim().is_empty() { app.id = generar_id_local(); }
        if app.configuracion.is_null() {
            app.configuracion = serde_json::json!({});
        }
        let clave = clave_aplicacion(&app);
        let ya_esta = aplicaciones.iter().any(|a| a.id == app.id
                || (clave.is_some() && clave_aplicacion(a) == clave))
            || servicios.iter().any(|s| s.id == app.id);
        if ya_esta { continue; }
        if guardar_aplicacion(bd, &app) {
            aplicaciones.push(app);
            anadidas += 1;
        }
    }
    if anadidos > 0 || anadidas > 0 {
        println!("Monitorizados añadidos en el agente: {anadidos} procesos, {anadidas} aplicaciones.");
    }
    (anadidos, anadidas)
}

/// Importa procesos y aplicaciones conservando sus ids (migración
/// desde el centro): upsert por id en SQLite y en memoria, sin
/// deduplicar por contenido. Devuelve cuántos se han importado.
fn importar_monitorizados(bd: &rusqlite::Connection,
                          servicios: &mut Vec<ServicioMonitorizado>,
                          aplicaciones: &mut Vec<AplicacionMonitorizada>,
                          procesos: Vec<ServicioMonitorizado>,
                          nuevas: Vec<AplicacionMonitorizada>) -> usize {
    let mut importados = 0;
    for mut sv in procesos {
        if sv.id.trim().is_empty() { sv.id = generar_id_local(); }
        if guardar_servicio(bd, &sv) {
            match servicios.iter_mut().find(|s| s.id == sv.id) {
                Some(previo) => *previo = sv,
                None => servicios.push(sv),
            }
            importados += 1;
        }
    }
    for mut app in nuevas {
        if app.id.trim().is_empty() { app.id = generar_id_local(); }
        if app.configuracion.is_null() {
            app.configuracion = serde_json::json!({});
        }
        if guardar_aplicacion(bd, &app) {
            match aplicaciones.iter_mut().find(|a| a.id == app.id) {
                Some(previa) => *previa = app,
                None => aplicaciones.push(app),
            }
            importados += 1;
        }
    }
    if importados > 0 {
        println!("Monitorizados importados en el agente: {importados}.");
    }
    importados
}

/// Borra un monitorizado (proceso o aplicación) de SQLite y de la
/// memoria, con su alias e histórico locales. Devuelve si existía.
fn borrar_monitorizado(bd: &rusqlite::Connection,
                       servicios: &mut Vec<ServicioMonitorizado>,
                       aplicaciones: &mut Vec<AplicacionMonitorizada>,
                       servicio_id: &str) -> bool {
    let en_memoria = servicios.iter().any(|sv| sv.id == servicio_id)
        || aplicaciones.iter().any(|app| app.id == servicio_id);
    servicios.retain(|sv| sv.id != servicio_id);
    aplicaciones.retain(|app| app.id != servicio_id);
    let borrados = bd.execute("DELETE FROM servicios_monitorizados WHERE id=?1",
            rusqlite::params![servicio_id]).unwrap_or(0)
        + bd.execute("DELETE FROM aplicaciones_monitorizadas WHERE id=?1",
            rusqlite::params![servicio_id]).unwrap_or(0);
    let _ = bd.execute("DELETE FROM alias_local WHERE servicio_id=?1",
        rusqlite::params![servicio_id]);
    logs::borrar_config(bd, servicio_id);
    logs::borrar_monitores_de_servicio(bd, servicio_id);
    let _ = bd.execute("DELETE FROM servicios_historico WHERE servicio_id=?1",
        rusqlite::params![servicio_id]);
    en_memoria || borrados > 0
}

/// La lista completa que vive en el agente, con los alias locales.
fn listar_monitorizados(bd: &rusqlite::Connection,
                        servicios: &[ServicioMonitorizado],
                        aplicaciones: &[AplicacionMonitorizada]) -> serde_json::Value {
    serde_json::json!({
        "servicios": servicios,
        "aplicaciones": aplicaciones,
        "alias": cargar_alias(bd),
        "logs": logs::cargar_logs(bd),
    })
}

/// Campo de un comando: en la raíz, como el resto de tasks, o
/// dentro de "parametros" si el centro lo manda anidado.
fn campo_comando<'a>(comando: &'a serde_json::Value, clave: &str)
    -> Option<&'a serde_json::Value> {
    comando.get(clave)
        .or_else(|| comando.get("parametros").and_then(|p| p.get(clave)))
}

/// Listas {procesos, aplicaciones} de anadir/importar_monitorizados.
/// Si una lista viene mal formada no se aplica ninguna de las dos.
fn listas_monitorizados(comando: &serde_json::Value)
    -> Result<(Vec<ServicioMonitorizado>, Vec<AplicacionMonitorizada>), String> {
    let procesos = match campo_comando(comando, "procesos") {
        Some(lista) => serde_json::from_value::<Vec<ServicioMonitorizado>>(lista.clone())
            .map_err(|e| format!("procesos no válidos: {e}"))?,
        None => Vec::new(),
    };
    let aplicaciones = match campo_comando(comando, "aplicaciones") {
        Some(lista) => serde_json::from_value::<Vec<AplicacionMonitorizada>>(lista.clone())
            .map_err(|e| format!("aplicaciones no válidas: {e}"))?,
        None => Vec::new(),
    };
    Ok((procesos, aplicaciones))
}

/// Alias de visibilidad de servicios/aplicaciones. Viven SOLO aqui,
/// en el SQLite del agente: el centro los recibe en cada ciclo para
/// mostrarlos, pero nunca los guarda en su base de datos.
fn cargar_alias(bd: &rusqlite::Connection) -> serde_json::Value {
    let mut mapa = serde_json::Map::new();
    if let Ok(mut stmt) = bd.prepare("SELECT servicio_id, alias FROM alias_local") {
        if let Ok(filas) = stmt.query_map([], |f| Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?))) {
            for fila in filas.flatten() {
                mapa.insert(fila.0, serde_json::json!(fila.1));
            }
        }
    }
    serde_json::Value::Object(mapa)
}

fn guardar_alias(bd: &rusqlite::Connection, servicio_id: &str, alias: &str) {
    let alias = alias.trim();
    if alias.is_empty() {
        let _ = bd.execute("DELETE FROM alias_local WHERE servicio_id=?1",
            rusqlite::params![servicio_id]);
        println!("Alias borrado para el servicio {servicio_id}.");
    } else {
        let _ = bd.execute(
            "INSERT OR REPLACE INTO alias_local (servicio_id, alias) VALUES (?1,?2)",
            rusqlite::params![servicio_id, alias]);
        println!("Alias guardado en el agente para el servicio {servicio_id}: {alias}");
    }
}

/// Olvida un servicio/aplicacion: deja de monitorizarlo y borra su
/// alias e historico locales.
fn olvidar_servicio(bd: &rusqlite::Connection,
                    servicios: &mut Vec<ServicioMonitorizado>,
                    aplicaciones: &mut Vec<AplicacionMonitorizada>,
                    servicio_id: &str) {
    borrar_monitorizado(bd, servicios, aplicaciones, servicio_id);
    println!("Servicio {servicio_id} olvidado: ya no se monitoriza.");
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
    let mut comando = std::process::Command::new("powershell.exe");
    comando.args(["-NoProfile", "-NonInteractive", "-Command",
               "Get-CimInstance Win32_Service | Select-Object Name,DisplayName,State,StartMode,ProcessId | ConvertTo-Json -Compress"]);
    // Timeout duro: un PowerShell colgado no congela el ciclo.
    let Ok((true, salida, _)) =
        ejecutar_con_limite_completo(comando, 10, 8 * 1024 * 1024)
    else { return serde_json::json!([]) };
    let texto = String::from_utf8_lossy(&salida);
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
    let mut comando = std::process::Command::new("systemctl");
    comando.args(["show", "--all", "--type=service",
               "-p", "Id", "-p", "Description", "-p", "ActiveState",
               "-p", "SubState", "-p", "UnitFileState", "-p", "MainPID"]);
    // Timeout duro: un systemctl colgado no congela el ciclo.
    let Ok((true, salida, _)) =
        ejecutar_con_limite_completo(comando, 8, 8 * 1024 * 1024)
    else { return serde_json::json!([]) };
    let texto = String::from_utf8_lossy(&salida);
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
    // Un servicio parado y deshabilitado (arranque manual) deja de
    // estar cargado y desaparece de `show --all`: sin esto, al parar
    // una aplicación desde Farant se perdería su servicio y ya no se
    // podría arrancar. Se completa con los ficheros de unidad
    // instalados que no estén en la lista, como parados. Fuera
    // plantillas (nombre@.service) y alias (su destino ya va).
    let mut comando = std::process::Command::new("systemctl");
    comando.args(["list-unit-files", "--type=service", "--no-legend",
               "--no-pager"]);
    if let Ok((true, salida, _)) =
        ejecutar_con_limite_completo(comando, 8, 8 * 1024 * 1024) {
        {
            let texto = String::from_utf8_lossy(&salida);
            for linea in texto.lines() {
                let mut partes = linea.split_whitespace();
                let (Some(unidad), Some(estado_fichero)) =
                    (partes.next(), partes.next()) else { continue };
                if unidad.contains("@.") || estado_fichero == "alias" {
                    continue;
                }
                let nombre = unidad.strip_suffix(".service")
                    .unwrap_or(unidad).to_string();
                if lista.iter().any(|sv| sv.get("nombre")
                    .and_then(|v| v.as_str()) == Some(nombre.as_str())) {
                    continue;
                }
                lista.push(serde_json::json!({
                    "nombre": nombre,
                    "nombre_visible": "",
                    "estado": "parado",
                    "estado_original": "inactive/dead",
                    "tipo_inicio": tipo_inicio_normalizado(estado_fichero),
                    "pid": 0,
                }));
            }
        }
    }
    serde_json::Value::Array(lista)
}

/// ¿El nombre es un servicio que el agente puede tocar? El centro ya
/// deriva el nombre de la correlación con la aplicación monitorizada
/// (el usuario no lo escribe), pero el agente revalida: sin caracteres
/// de shell/PowerShell y nunca el propio agente de Farant (pararse a
/// sí mismo dejaría el servidor sin monitorizar y sin vuelta atrás).
fn nombre_servicio_controlable(nombre: &str) -> bool {
    let nombre = nombre.trim();
    if nombre.is_empty() || nombre.chars().count() > 128 { return false; }
    if !nombre.chars().all(|c| c.is_alphanumeric()
        || matches!(c, '.' | '_' | '-' | '$' | '@' | ':' | ' ')) {
        return false;
    }
    let bajo = nombre.to_lowercase();
    !(bajo.starts_with("farantagent") || bajo.starts_with("farant-agent")
        || bajo == "farant")
}

/// Ejecuta un comando esperando como mucho `segundos`; si se pasa,
/// lo mata y devuelve error. Devuelve (éxito, stdout, stderr)
/// guardando como mucho `tope_bytes` de cada salida (el resto se
/// drena y se descarta). Es la vía para systemctl/docker/pm2 y
/// demás comandos del sistema: uno colgado no puede congelar el
/// ciclo de 10 s ni el instalador. La salida se drena en hilos
/// mientras corre: sin eso, un comando que escribe más que el
/// búfer de la tubería (systemctl show --all, por ejemplo) se
/// bloqueaba escribiendo y nosotros esperándolo.
pub(crate) fn ejecutar_con_limite_completo(
    mut comando: std::process::Command, segundos: u64, tope_bytes: usize)
    -> Result<(bool, Vec<u8>, Vec<u8>), String> {
    use std::io::Read;
    comando.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut hijo = comando.spawn()
        .map_err(|e| format!("no se pudo ejecutar el comando del sistema: {e}"))?;
    let drenar = |flujo: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        if let Some(mut flujo) = flujo {
            std::thread::spawn(move || {
                let mut guardado: Vec<u8> = Vec::new();
                let mut bufer = [0u8; 8192];
                loop {
                    match flujo.read(&mut bufer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let hueco = tope_bytes.saturating_sub(guardado.len());
                            guardado.extend_from_slice(&bufer[..n.min(hueco)]);
                        }
                    }
                }
                let _ = tx.send(guardado);
            });
        } else {
            let _ = tx.send(Vec::new());
        }
        rx
    };
    let rx_salida = drenar(hijo.stdout.take()
        .map(|f| Box::new(f) as Box<dyn Read + Send>));
    let rx_errores = drenar(hijo.stderr.take()
        .map(|f| Box::new(f) as Box<dyn Read + Send>));
    let inicio = std::time::Instant::now();
    let estado = loop {
        match hijo.try_wait() {
            Ok(Some(estado)) => break estado,
            Ok(None) => {
                if inicio.elapsed() >= std::time::Duration::from_secs(segundos) {
                    let _ = hijo.kill();
                    let _ = hijo.wait();
                    return Err(format!(
                        "el comando del sistema no ha terminado en {segundos} segundos y se ha cancelado"));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(format!("no se pudo esperar al comando: {e}")),
        }
    };
    // Un nieto que herede la tubería podría dejar el hilo de drenado
    // esperando: se espera como mucho 2 s por salida y si no, se
    // sigue con lo que haya (el hilo muere al cerrarse la tubería).
    let recoger = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_default()
    };
    Ok((estado.success(), recoger(rx_salida), recoger(rx_errores)))
}

/// Como ejecutar_con_limite_completo, pero devuelve solo un texto
/// corto para enseñar el motivo si el sistema rechaza la acción.
fn ejecutar_con_limite(comando: std::process::Command, segundos: u64)
    -> Result<(bool, String), String> {
    let (ok, salida, errores) =
        ejecutar_con_limite_completo(comando, segundos, 64 * 1024)?;
    let mut texto = String::from_utf8_lossy(&errores).trim().to_string();
    if texto.is_empty() {
        texto = String::from_utf8_lossy(&salida).trim().to_string();
    }
    Ok((ok, texto.chars().take(500).collect()))
}

/// Parar, arrancar o reiniciar un servicio del sistema operativo.
/// Antes de tocar nada se comprueba que el servicio existe con ese
/// nombre exacto y que su estado permite la acción (no se arranca lo
/// que ya corre ni se para lo que ya está parado). Windows usa
/// Stop/Start/Restart-Service con -Force (los servicios dependientes
/// se paran también, como hace systemctl en Linux con las unidades
/// que dependen de la parada). Devuelve {ok, estado} o {ok:false,
/// error} en claro para la interfaz.
fn accion_servicio_sistema(nombre: &str, accion: &str) -> serde_json::Value {
    let nombre = nombre.trim();
    if !matches!(accion, "parar" | "arrancar" | "reiniciar") {
        return serde_json::json!({"ok": false, "error": "Acción no válida."});
    }
    if !nombre_servicio_controlable(nombre) {
        return serde_json::json!({"ok": false,
            "error": "Ese servicio no se puede controlar desde Farant."});
    }
    let lista = listar_servicios_sistema();
    let actual = lista.as_array().and_then(|servicios| servicios.iter().find(|sv| {
        sv.get("nombre").and_then(|v| v.as_str())
            .map(|n| n.eq_ignore_ascii_case(nombre)).unwrap_or(false)
    }));
    let Some(actual) = actual else {
        return serde_json::json!({"ok": false, "error": format!(
            "El servicio «{nombre}» ya no existe en este servidor.")});
    };
    let estado = actual.get("estado").and_then(|v| v.as_str()).unwrap_or("");
    let permitido = match accion {
        "parar" => matches!(estado, "corriendo" | "pausado"),
        "arrancar" => estado == "parado",
        _ => matches!(estado, "corriendo" | "parado" | "pausado"),
    };
    if !permitido {
        return serde_json::json!({"ok": false, "error": format!(
            "El servicio «{nombre}» está {estado} y no se puede {} ahora.",
            match accion { "parar" => "parar", "arrancar" => "arrancar",
                           _ => "reiniciar" })});
    }
    println!("Acción sobre el servicio «{nombre}»: {accion} (estaba {estado}).");
    let resultado = ejecutar_accion_servicio(nombre, accion);
    match resultado {
        Ok(()) => {
            // Estado real tras la acción, releído del sistema.
            let lista = listar_servicios_sistema();
            let nuevo = lista.as_array().and_then(|servicios| servicios.iter().find(|sv| {
                sv.get("nombre").and_then(|v| v.as_str())
                    .map(|n| n.eq_ignore_ascii_case(nombre)).unwrap_or(false)
            })).and_then(|sv| sv.get("estado").and_then(|v| v.as_str()))
                .unwrap_or("desconocido").to_string();
            serde_json::json!({"ok": true, "estado": nuevo})
        }
        Err(error) => serde_json::json!({"ok": false, "error": error}),
    }
}

#[cfg(windows)]
fn ejecutar_accion_servicio(nombre: &str, accion: &str) -> Result<(), String> {
    let cmdlet = match accion {
        "parar" => "Stop-Service",
        "arrancar" => "Start-Service",
        _ => "Restart-Service",
    };
    // El nombre ya pasó la validación (sin comillas); aun así se
    // escapa la comilla simple por si acaso.
    let escapado = nombre.replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference='Stop'; try {{ {cmdlet} -Name '{escapado}' -Force }} \
         catch {{ Write-Error $_.Exception.Message; exit 1 }}");
    let mut comando = std::process::Command::new("powershell.exe");
    comando.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let (ok, texto) = ejecutar_con_limite(comando, 60)?;
    if ok { Ok(()) } else {
        Err(if texto.is_empty() {
            format!("Windows ha rechazado {} el servicio «{nombre}».",
                    match accion { "parar" => "parar", "arrancar" => "arrancar",
                                   _ => "reiniciar" })
        } else { texto })
    }
}

#[cfg(not(windows))]
fn ejecutar_accion_servicio(nombre: &str, accion: &str) -> Result<(), String> {
    let verbo = match accion {
        "parar" => "stop",
        "arrancar" => "start",
        _ => "restart",
    };
    let unidad = if nombre.ends_with(".service") {
        nombre.to_string()
    } else {
        format!("{nombre}.service")
    };
    let mut comando = std::process::Command::new("systemctl");
    comando.args([verbo, "--", &unidad]);
    let (ok, texto) = ejecutar_con_limite(comando, 60)?;
    if ok { Ok(()) } else {
        Err(if texto.is_empty() {
            format!("systemctl ha rechazado {} el servicio «{nombre}».",
                    match accion { "parar" => "parar", "arrancar" => "arrancar",
                                   _ => "reiniciar" })
        } else { texto })
    }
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
    // Cada versión funciona independiente, sin saber si hay otra: envía
    // su monitorización cada 10 s y mantiene su escucha. Si dos
    // versiones corren a la vez, el centro detecta las dos conexiones
    // y prioriza la más alta para tasks y estado; esta no nota nada.
    log::iniciar();
    registrar_ejecutables_conocidos();
    let servidor = std::env::var("FARANT_SERVIDOR").unwrap_or_else(|_| SERVIDOR_DEFECTO.into());
    // Timeouts siempre: si el centro se cae o se queda colgado, ningun
    // envio bloquea el bucle; a los 15 s se da por fallido y el ciclo
    // de 10 s sigue reintentando sin parar nunca.
    let cliente = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(15))
        .build().unwrap_or_else(|_| reqwest::Client::new());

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

    // 2) El SQLite local se abre (y hace los cambios de esquema de
    //    esta version) ANTES de conectar: asi, cuando el centro ve
    //    esta version conectada, sus cambios ya estan hechos. Es lo
    //    que permite al centro dar una actualizacion por buena solo
    //    cuando la version nueva lleva unos segundos conectada, y
    //    no borrar la anterior antes de tiempo.
    let bd = abrir_bd();

    // 3) Una sola conexión HTTPS persistente bidireccional: por ella
    //    suben métricas y respuestas de tasks (canal de salida) y
    //    bajan comandos (canal de comandos). Sin polling.
    let (tx_comandos, mut rx_comandos) =
        tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let (tx_salida, rx_salida) =
        tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let conectado = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let cfg_conexion = cfg.clone();
        let conectado_conexion = conectado.clone();
        tokio::spawn(async move {
            conexion_persistente(cfg_conexion, rx_salida, tx_comandos,
                                 conectado_conexion).await
        });
    }

    // 4) Bucle de monitorización cada 10 segundos. Los servicios a
    //    monitorizar se recuerdan en el SQLite local entre reinicios.
    let mut servicios = cargar_servicios(&bd);
    let mut aplicaciones_guardadas = cargar_aplicaciones(&bd);
    // Flag legado de antes de que la lista de aplicaciones viviera
    // en el agente: mientras el centro no migre, sigue activando el
    // envío de procesos y servicios del sistema en cada ciclo.
    let mut aplicaciones_legado = aplicaciones_activas(&bd);
    if !servicios.is_empty() || !aplicaciones_guardadas.is_empty() {
        println!("Recordados {} servicios y {} aplicaciones a monitorizar desde el histórico local.",
            servicios.len(), aplicaciones_guardadas.len());
    }
    let mut sistema = System::new_all();
    let mut usuarios = Users::new_with_refreshed_list();
    let mut discos = Disks::new_with_refreshed_list();
    sistema.refresh_cpu_usage();
    sistema.refresh_processes(ProcessesToUpdate::All, true);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    println!("Farant Agent {VERSION} en marcha. Conexión persistente única; enviando consumos cada 10 segundos.");
    let mut intervalo = tokio::time::interval(std::time::Duration::from_secs(10));
    loop {
        tokio::select! {
            _ = intervalo.tick() => {
                // Usuarios del sistema al día: uno creado tras el
                // arranque aparecía sin nombre en los procesos.
                usuarios.refresh();
                // Scripts programados (cada ciclo o cada X minutos):
                // corren en su tarea, sin bloquear la monitorización.
                scripts::revisar_programados();
                // Comprobaciones periódicas y queries programadas
                // (cada ciclo o cada X segundos), sin tasks.
                comprobaciones::revisar_programadas();
                enviar_metricas(&tx_salida, &conectado, &bd, &mut sistema, &usuarios, &mut discos,
                                &mut servicios, &aplicaciones_guardadas,
                                &mut aplicaciones_legado).await;
            }
            Some(comando) = rx_comandos.recv() => {
                usuarios.refresh();
                procesar_comando(&cfg, &tx_salida, &bd, &mut sistema, &usuarios, &discos,
                                 &mut servicios, &mut aplicaciones_guardadas,
                                 &mut aplicaciones_legado, &comando).await;
            }
        }
    }
}

// Mantiene abierta la unica conexion persistente con el centro:
// POST con cuerpo chunked de subida (NDJSON: metricas y respuestas
// de tasks) y respuesta chunked de bajada (NDJSON: comandos, tasks
// y latido cada 20 s). Si el centro cae, se reinicia o la conexion
// se corta, reintenta cada 10 s sin parar nunca.
async fn conexion_persistente(
    cfg: Config,
    rx_salida: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    tx_comandos: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    conectado: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use futures_util::StreamExt;
    use std::sync::atomic::Ordering;
    // El receptor de salida sobrevive a las reconexiones.
    let rx_salida = std::sync::Arc::new(tokio::sync::Mutex::new(rx_salida));
    let mut rechazos_auth: u64 = 0;
    loop {
        // Sin timeout total: la conexion debe vivir indefinidamente.
        // Solo timeout de conexion inicial.
        let cliente = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build().unwrap_or_else(|_| reqwest::Client::new());
        let subida = futures_util::stream::unfold(rx_salida.clone(), |rx| async move {
            let mensaje = rx.lock().await.recv().await?;
            let mut linea = serde_json::to_vec(&mensaje).unwrap_or_default();
            linea.push(b'\n');
            Some((Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(linea)), rx))
        });
        println!("Abriendo la conexión persistente con el centro…");
        let envio = cliente.post(format!("{}/api/agente/conexion", cfg.servidor))
            .header("x-farant-token", &cfg.token)
            .header("x-farant-version", VERSION)
            .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
            .body(reqwest::Body::wrap_stream(subida))
            .send().await;
        match envio {
            Ok(resp) if resp.status().is_success() => {
                rechazos_auth = 0;
                conectado.store(true, Ordering::Relaxed);
                println!("Conexión persistente abierta con el centro.");
                let mut flujo = resp.bytes_stream();
                let mut bufer: Vec<u8> = Vec::new();
                loop {
                    // El centro manda latido cada 20 s: 45 s sin nada
                    // significa conexion muerta, a reconectar.
                    let trozo = tokio::time::timeout(
                        std::time::Duration::from_secs(45), flujo.next()).await;
                    let trozo = match trozo {
                        Ok(Some(Ok(trozo))) => trozo,
                        Ok(Some(Err(e))) => {
                            eprintln!("Conexión persistente interrumpida: {e}");
                            break;
                        }
                        Ok(None) => {
                            eprintln!("El centro cerró la conexión persistente.");
                            break;
                        }
                        Err(_) => {
                            eprintln!("Sin latido del centro en 45 s; reconectando.");
                            break;
                        }
                    };
                    bufer.extend_from_slice(&trozo);
                    if bufer.len() > 16 * 1024 * 1024 {
                        eprintln!("Mensaje del centro demasiado grande; reconectando.");
                        break;
                    }
                    while let Some(pos) = bufer.iter().position(|b| *b == b'\n') {
                        let linea: Vec<u8> = bufer.drain(..=pos).collect();
                        if let Ok(comando) =
                            serde_json::from_slice::<serde_json::Value>(&linea) {
                            if comando.get("tipo").and_then(|t| t.as_str())
                                != Some("latido") {
                                let _ = tx_comandos.send(comando);
                            }
                        }
                    }
                }
            }
            Ok(resp) => {
                let codigo = resp.status();
                if codigo.as_u16() == 401 || codigo.as_u16() == 403 {
                    // Token definitivo revocado o servidor borrado
                    // en Farant: error visible la primera vez y
                    // luego cada ~5 min, sin spam cada 10 s.
                    rechazos_auth += 1;
                    if rechazos_auth == 1 || rechazos_auth % 30 == 0 {
                        eprintln!("ERROR: el centro rechaza el token de este servidor ({codigo}, intento {rechazos_auth}). El servidor puede haberse borrado en Farant o el token estar revocado: este agente ya no monitoriza nada. Para volver a registrarlo, desinstala todo (o borra {}) y ejecuta un instalador nuevo con un token nuevo. Se sigue reintentando cada 10 s.", ruta_config().display());
                    }
                } else {
                    rechazos_auth = 0;
                    eprintln!("La conexión persistente fue rechazada ({codigo}).");
                }
            }
            Err(e) => {
                rechazos_auth = 0;
                eprintln!("Sin conexión con el centro: {e}");
            }
        }
        conectado.store(false, Ordering::Relaxed);
        // Con rechazo de autenticación el aviso ya va espaciado:
        // no repetir «reintentando» cada 10 s en el log.
        if rechazos_auth == 0 {
            eprintln!("Reintentando la conexión en 10 s…");
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}


/// Nombre de fichero del ejecutable de una versión.
fn nombre_ejecutable(version: &str) -> String {
    if cfg!(windows) { format!("farant-agent-{version}.exe") }
    else { format!("farant-agent-{version}") }
}

/// Carpeta donde vive este ejecutable: la que eligió el usuario al
/// poner el primero. Las actualizaciones se instalan siempre ahí,
/// nunca en una carpeta decidida por nosotros.
fn carpeta_ejecutable() -> PathBuf {
    std::env::current_exe().ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Ruta donde debe quedar el ejecutable de una versión: junto al
/// actual, en la carpeta del usuario.
fn ruta_ejecutable_version(version: &str) -> PathBuf {
    carpeta_ejecutable().join(nombre_ejecutable(version))
}

/// Carpeta donde las versiones anteriores a 0.7.10 se copiaban solas
/// (ProgramData\Farant\bin en Windows, /usr/local/bin en Linux). Solo
/// se consulta para poder desinstalar esas versiones viejas; nunca
/// se instala nada nuevo ahí.
fn ruta_ejecutable_legado(version: &str) -> PathBuf {
    if cfg!(windows) {
        carpeta_datos().join("bin").join(nombre_ejecutable(version))
    } else {
        PathBuf::from("/usr/local/bin").join(nombre_ejecutable(version))
    }
}

/// Ruta del ejecutable según el BINARY_PATH_NAME de `sc qc`.
fn extraer_ruta_binpath_windows(texto: &str) -> Option<PathBuf> {
    for linea in texto.lines() {
        if !linea.contains("BINARY_PATH_NAME") { continue; }
        let valor = linea.split_once(':')?.1.trim();
        let ruta = if let Some(resto) = valor.strip_prefix('"') {
            resto.split('"').next()?
        } else {
            valor.split(" --").next()?.trim()
        };
        if !ruta.is_empty() { return Some(PathBuf::from(ruta)); }
    }
    None
}

/// Ruta del ejecutable según el ExecStart de una unidad systemd.
fn extraer_ruta_execstart(texto: &str) -> Option<PathBuf> {
    for linea in texto.lines() {
        let Some(valor) = linea.trim().strip_prefix("ExecStart=") else { continue };
        let valor = valor.trim();
        let ruta = if let Some(resto) = valor.strip_prefix('"') {
            // Dentro de comillas systemd escapa \" y %% es un % literal.
            let mut ruta = String::new();
            let mut chars = resto.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => { if let Some(siguiente) = chars.next() { ruta.push(siguiente); } }
                    '%' => { let _ = chars.next(); ruta.push('%'); }
                    _ => ruta.push(c),
                }
            }
            ruta
        } else {
            valor.split_whitespace().next()?.replace("%%", "%")
        };
        if !ruta.is_empty() { return Some(PathBuf::from(ruta)); }
    }
    None
}

/// Ruta a la que apunta el servicio de esa versión, si está
/// registrado: es donde vive de verdad su ejecutable, aunque no
/// esté junto al nuestro (p. ej. el usuario lo movió de carpeta).
fn ruta_desde_servicio(version: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let salida = std::process::Command::new("sc.exe")
            .args(["qc", &format!("FarantAgent-{version}")]).output().ok()?;
        extraer_ruta_binpath_windows(&String::from_utf8_lossy(&salida.stdout))
    }
    #[cfg(not(windows))]
    {
        let unidad = format!("/etc/systemd/system/farant-agent-{version}.service");
        extraer_ruta_execstart(&std::fs::read_to_string(unidad).ok()?)
    }
}

/// Todas las rutas donde puede estar el ejecutable de una versión:
/// este mismo si es la propia, la que diga su servicio, junto al
/// actual en la carpeta del usuario y la legada de antes de 0.7.10.
/// Al desinstalar hay que borrarlas todas: si solo se borra una, la
/// otra copia queda como residuo.
fn rutas_ejecutable_version(version: &str) -> Vec<PathBuf> {
    let mut rutas: Vec<PathBuf> = Vec::new();
    let mut anadir = |ruta: PathBuf| {
        if !rutas.contains(&ruta) { rutas.push(ruta); }
    };
    if version == VERSION {
        if let Ok(exe) = std::env::current_exe() { anadir(exe); }
    }
    if let Some(ruta) = ruta_desde_servicio(version) { anadir(ruta); }
    // Rutas registradas al instalar/arrancar cada versión: en Linux
    // una versión vieja podía vivir a la vez en la carpeta donde el
    // usuario puso el ejecutable y en /usr/local/bin (se copiaba
    // sola), y sin este registro la copia de la carpeta del usuario
    // quedaba como residuo al borrarla desde otra carpeta.
    if let Some(registradas) = leer_registro_ejecutables().get(version) {
        for ruta in registradas { anadir(PathBuf::from(ruta)); }
    }
    anadir(ruta_ejecutable_version(version));
    anadir(ruta_ejecutable_legado(version));
    rutas
}

/// Registro local de dónde vive el ejecutable de cada versión
/// (carpeta de datos, junto a la configuración; no es configuración
/// ni histórico, solo rutas para poder borrar sin dejar residuos).
fn ruta_registro_ejecutables() -> PathBuf {
    carpeta_datos().join("ejecutables.json")
}

fn leer_registro_ejecutables() -> std::collections::BTreeMap<String, Vec<String>> {
    std::fs::read_to_string(ruta_registro_ejecutables()).ok()
        .and_then(|texto| serde_json::from_str(&texto).ok())
        .unwrap_or_default()
}

fn registrar_ejecutable(version: &str, ruta: &std::path::Path) {
    let mut registro = leer_registro_ejecutables();
    let rutas = registro.entry(version.to_string()).or_default();
    let ruta = ruta.display().to_string();
    if rutas.contains(&ruta) { return; }
    rutas.push(ruta);
    let _ = std::fs::create_dir_all(carpeta_datos());
    let _ = std::fs::write(ruta_registro_ejecutables(),
                           serde_json::to_string_pretty(&registro).unwrap_or_default());
}

fn olvidar_ejecutable(version: &str) {
    let mut registro = leer_registro_ejecutables();
    if registro.remove(version).is_some() {
        let _ = std::fs::write(ruta_registro_ejecutables(),
                               serde_json::to_string_pretty(&registro).unwrap_or_default());
    }
}

/// Al arrancar, anota dónde vive esta versión y dónde dicen las
/// unidades systemd que viven las demás, para que borrar cualquiera
/// de ellas no deje su ejecutable como residuo.
fn registrar_ejecutables_conocidos() {
    if let Ok(exe) = std::env::current_exe() {
        registrar_ejecutable(VERSION, &exe);
    }
    #[cfg(not(windows))]
    if let Ok(entradas) = std::fs::read_dir("/etc/systemd/system") {
        for entrada in entradas.flatten() {
            let nombre = entrada.file_name().to_string_lossy().to_string();
            if let Some(version) = nombre.strip_prefix("farant-agent-")
                .and_then(|resto| resto.strip_suffix(".service")) {
                if version_valida(version) {
                    if let Some(ruta) = ruta_desde_servicio(version) {
                        registrar_ejecutable(version, &ruta);
                    }
                }
            }
        }
    }
}

/// Ruta real de una versión ya instalada: la primera de sus rutas
/// posibles que exista.
fn ruta_ejecutable_existente(version: &str) -> PathBuf {
    let rutas = rutas_ejecutable_version(version);
    rutas.iter().find(|r| r.exists()).cloned()
        .unwrap_or_else(|| ruta_ejecutable_version(version))
}

/// Borra los ejecutables dados reintentando durante unos 30 s: en
/// Windows el proceso del servicio tarda en salir tras el stop y
/// mientras tanto el fichero está bloqueado; un único intento lo
/// dejaba como residuo. Solo toca esas rutas exactas: ni otras
/// versiones ni la configuración/histórico.
fn borrar_ejecutables(rutas: &[PathBuf]) -> bool {
    for intento in 0..60 {
        let mut quedan = false;
        for ruta in rutas {
            if ruta.exists() && std::fs::remove_file(ruta).is_err() && ruta.exists() {
                quedan = true;
            }
        }
        if !quedan { return true; }
        if intento < 59 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    rutas.iter().all(|r| !r.exists())
}

fn version_valida(v: &str) -> bool {
    // Solo numeros y puntos (0.7.4): nada de "..", guiones ni rutas,
    // porque la version acaba en rutas de fichero y nombres de servicio.
    !v.is_empty() && v.len() <= 32
        && v.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !v.starts_with('.') && !v.ends_with('.') && !v.contains("..")
}

/// Task actualizar_agente: descarga la nueva versión del enlace que
/// manda el centro, verifica su SHA-256 contra el checksum del task y
/// solo si coincide la guarda y la ejecuta para que instale su
/// servicio. Si el checksum no coincide no se escribe ni se ejecuta
/// nada. Esta versión sigue funcionando sin notar nada.
async fn tarea_actualizar_agente(cfg: &Config, comando: &serde_json::Value) -> serde_json::Value {
    let version = comando.get("version").and_then(|v| v.as_str()).unwrap_or("");
    let checksum = comando.get("checksum_sha256").and_then(|v| v.as_str())
        .unwrap_or("").to_lowercase();
    // La URL del task no se obedece: se descarga siempre del centro
    // configurado. Si no, un task manipulado haria POST del token
    // del agente a un servidor ajeno.
    let url = format!("{}/api/agente/descargar-version", cfg.servidor.trim_end_matches('/'));
    if !version_valida(version) || checksum.len() != 64
        || !checksum.chars().all(|c| c.is_ascii_hexdigit()) {
        return serde_json::json!({"ok": false, "error": "task de actualización incompleto"});
    }
    let sistema = if cfg!(windows) { "windows" } else { "linux" };
    let cliente = match reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(300)).build() {
        Ok(c) => c,
        Err(e) => return serde_json::json!({"ok": false, "error": format!("cliente HTTP: {e}")}),
    };
    let respuesta = cliente.post(&url)
        .json(&serde_json::json!({"token": cfg.token, "sistema": sistema, "version": version}))
        .send().await;
    let binario = match respuesta {
        Ok(r) if r.status().is_success() => {
            // Tope de 128 MB leyendo por trozos: nada de agotar la
            // memoria con una descarga infinita.
            use futures_util::StreamExt;
            let mut flujo = r.bytes_stream();
            let mut datos: Vec<u8> = Vec::new();
            let mut error: Option<String> = None;
            while let Some(trozo) = flujo.next().await {
                match trozo {
                    Ok(t) => {
                        datos.extend_from_slice(&t);
                        if datos.len() > 128 * 1024 * 1024 {
                            error = Some("descarga demasiado grande".into());
                            break;
                        }
                    }
                    Err(e) => { error = Some(format!("descarga interrumpida: {e}")); break; }
                }
            }
            match error {
                Some(e) => return serde_json::json!({"ok": false, "error": e}),
                None => datos,
            }
        }
        Ok(r) => return serde_json::json!({"ok": false,
            "error": format!("descarga rechazada por el centro ({})", r.status())}),
        Err(e) => return serde_json::json!({"ok": false, "error": format!("sin conexión para descargar: {e}")}),
    };
    use sha2::Digest;
    let calculado = format!("{:x}", sha2::Sha256::digest(&binario));
    if calculado != checksum {
        eprintln!("Actualización a {version} rechazada: el checksum no coincide.");
        return serde_json::json!({"ok": false, "version": version,
            "error": "el checksum del ejecutable descargado no coincide; no se ha ejecutado nada"});
    }
    // Junto a este ejecutable, en la carpeta que eligió el usuario.
    // Si no se puede escribir ahí se devuelve el error: nunca se
    // guarda en otra carpeta por nuestra cuenta. Escritura atómica:
    // temporal en la misma carpeta, fsync y renombrado, para que un
    // corte a mitad no deje un ejecutable truncado con el nombre
    // bueno (que luego el centro daría por instalado).
    let destino = ruta_ejecutable_version(version);
    let temporal = destino.with_file_name(format!(
        "{}.tmp-{}", nombre_ejecutable(version), std::process::id()));
    let guardar = (|| -> Result<(), String> {
        use std::io::Write;
        let mut fichero = std::fs::File::create(&temporal)
            .map_err(|e| format!("no se pudo guardar en {}: {e}", destino.display()))?;
        fichero.write_all(&binario)
            .map_err(|e| format!("no se pudo guardar en {}: {e}", destino.display()))?;
        fichero.sync_all()
            .map_err(|e| format!("no se pudo guardar en {}: {e}", destino.display()))?;
        drop(fichero);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporal,
                std::fs::Permissions::from_mode(0o750));
        }
        std::fs::rename(&temporal, &destino)
            .map_err(|e| format!("no se pudo guardar en {}: {e}", destino.display()))?;
        // Fsync de la carpeta: que el renombrado sobreviva a un corte.
        #[cfg(unix)]
        if let Some(carpeta) = destino.parent() {
            if let Ok(dir) = std::fs::File::open(carpeta) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if let Err(e) = guardar {
        let _ = std::fs::remove_file(&temporal);
        return serde_json::json!({"ok": false, "error": e});
    }
    // Ejecutarlo instala su servicio versionado y se cierra; esta
    // versión sigue corriendo y el centro priorizará la nueva.
    // Timeout duro: un instalador colgado no deja el task en curso
    // para siempre.
    match ejecutar_con_limite(std::process::Command::new(&destino), 120) {
        Ok((true, _)) => {
            registrar_ejecutable(version, &destino);
            println!("Actualización: servicio de la versión {version} instalado en {}.", destino.display());
            serde_json::json!({"ok": true, "version": version, "ruta": destino.display().to_string(),
                "detalle": format!("descargado junto al ejecutable actual en {}, checksum verificado y servicio instalado", destino.display())})
        }
        Ok((false, texto)) => serde_json::json!({"ok": false, "version": version,
            "error": format!("el instalador de {version} falló: {texto}")}),
        Err(e) => serde_json::json!({"ok": false, "version": version,
            "error": format!("no se pudo ejecutar el instalador: {e}")}),
    }
}

/// ¿Sigue registrado el servicio de esa versión?
fn servicio_existe(version: &str) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("sc.exe")
            .args(["query", &format!("FarantAgent-{version}")]).output()
            .map(|s| s.status.success()).unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(
            &format!("/etc/systemd/system/farant-agent-{version}.service")).exists()
    }
}

/// Quita el servicio de una versión sin pasar por su ejecutable:
/// hace falta cuando el ejecutable ya no está donde se buscaba y
/// antes se respondía «no instalada» dejando el servicio huérfano.
/// Solo toca el servicio de esa versión.
fn desinstalar_servicio_directo(version: &str) -> bool {
    #[cfg(windows)]
    {
        let nombre = format!("FarantAgent-{version}");
        if !servicio_existe(version) { return true; }
        let _ = std::process::Command::new("sc.exe").args(["stop", &nombre]).output();
        for _ in 0..60 {
            match std::process::Command::new("sc.exe").args(["query", &nombre]).output() {
                Ok(s) if s.status.success()
                    && String::from_utf8_lossy(&s.stdout).contains("STOPPED") => break,
                Ok(s) if !s.status.success() => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(500)),
            }
        }
        std::process::Command::new("sc.exe").args(["delete", &nombre]).output()
            .map(|s| s.status.success()).unwrap_or(false)
            || !servicio_existe(version)
    }
    #[cfg(not(windows))]
    {
        let unidad = format!("/etc/systemd/system/farant-agent-{version}.service");
        if !std::path::Path::new(&unidad).exists() { return true; }
        let mut comando = std::process::Command::new("systemctl");
        comando.args(["disable", "--now", &format!("farant-agent-{version}")]);
        let _ = ejecutar_con_limite(comando, 60);
        let borrada = std::fs::remove_file(&unidad).is_ok()
            || !std::path::Path::new(&unidad).exists();
        let mut comando = std::process::Command::new("systemctl");
        comando.arg("daemon-reload");
        let _ = ejecutar_con_limite(comando, 30);
        borrada
    }
}

/// Task desinstalar_agente: ejecuta --uninstall con el ejecutable de
/// esa versión (solo desinstala su propio servicio) y después borra
/// TODAS las copias de su ejecutable (carpeta del usuario, servicio,
/// registro y legada), sin tocar otras versiones ni la
/// configuración/histórico. Si es esta misma versión, se responde
/// primero y un proceso auxiliar hace el trabajo unos segundos
/// después, cuando la respuesta ya ha salido.
fn tarea_desinstalar_agente(comando: &serde_json::Value) -> serde_json::Value {
    let version = comando.get("version").and_then(|v| v.as_str()).unwrap_or("");
    if !version_valida(version) {
        return serde_json::json!({"ok": false, "error": "versión no válida"});
    }
    // Anotar antes de borrar dónde viven las versiones: el registro
    // y las unidades son la única pista de las copias fuera de esta
    // carpeta (en Linux, la de la carpeta del usuario).
    registrar_ejecutables_conocidos();
    let existentes: Vec<PathBuf> = rutas_ejecutable_version(version).into_iter()
        .filter(|r| r.exists()).collect();
    if existentes.is_empty() && !servicio_existe(version) {
        return serde_json::json!({"ok": true, "version": version,
            "detalle": "esa versión no estaba instalada en este servidor"});
    }
    let exe = existentes.first().cloned()
        .unwrap_or_else(|| ruta_ejecutable_existente(version));
    if version == VERSION {
        // Desinstalarse a uno mismo: auxiliar desacoplado que espera a
        // que respondamos, ejecuta --uninstall y borra el ejecutable.
        // La carpeta la elige el usuario y puede llevar apóstrofos:
        // se escapan para PowerShell ('') y para sh ('\'').
        #[cfg(windows)]
        let ruta = exe.display().to_string().replace('\'', "''");
        #[cfg(windows)]
        let lista = existentes.iter()
            .map(|r| format!("'{}'", r.display().to_string().replace('\'', "''")))
            .collect::<Vec<_>>().join(",");
        #[cfg(windows)]
        // Reintentar el borrado: el proceso del servicio tarda en
        // salir y mientras tanto el ejecutable está bloqueado.
        let lanzado = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command",
                   &format!("Start-Sleep 3; & '{ruta}' --uninstall; foreach ($r in @({lista})) {{ for ($i = 0; $i -lt 60 -and (Test-Path -LiteralPath $r); $i++) {{ try {{ Remove-Item -LiteralPath $r -Force -ErrorAction Stop }} catch {{ Start-Sleep 1 }} }} }}")])
            .spawn();
        #[cfg(not(windows))]
        let ruta = exe.display().to_string().replace('\'', "'\\''");
        #[cfg(not(windows))]
        let lista = existentes.iter()
            .map(|r| format!("'{}'", r.display().to_string().replace('\'', "'\\''")))
            .collect::<Vec<_>>().join(" ");
        #[cfg(not(windows))]
        // systemd-run lo saca del cgroup de este servicio: si no, al
        // parar el servicio systemd mataria tambien al auxiliar antes
        // de borrar el ejecutable. Se borran todas las copias de esta
        // versión (carpeta del usuario y legada), con reintentos.
        let guion = format!(
            "sleep 3; '{ruta}' --uninstall; for r in {lista}; do i=0; \
             while [ -e \"$r\" ] && [ $i -lt 60 ]; do rm -f \"$r\"; \
             i=$((i+1)); [ -e \"$r\" ] && sleep 1; done; done");
        #[cfg(not(windows))]
        let lanzado = std::process::Command::new("systemd-run")
            .args(["--collect", &format!("--unit=farant-desinstalar-{version}"),
                   "sh", "-c", &guion])
            .spawn()
            .or_else(|_| std::process::Command::new("sh")
                .args(["-c", &guion])
                .spawn());
        return match lanzado {
            Ok(_) => serde_json::json!({"ok": true, "version": version,
                "detalle": "desinstalación de esta versión lanzada"}),
            Err(e) => serde_json::json!({"ok": false, "version": version,
                "error": format!("no se pudo lanzar la desinstalación: {e}")}),
        };
    }
    // Desinstalar su servicio con su propio --uninstall; si su
    // ejecutable ya no está o eso falla, quitar el servicio
    // directamente. Después borrar todas las copias del ejecutable.
    let mut desinstalado = false;
    if exe.exists() {
        let mut comando = std::process::Command::new(&exe);
        comando.arg("--uninstall");
        desinstalado = ejecutar_con_limite(comando, 60)
            .map(|(ok, _)| ok).unwrap_or(false);
    }
    if !desinstalado {
        desinstalado = desinstalar_servicio_directo(version);
    }
    let borrado = borrar_ejecutables(&existentes);
    if borrado { olvidar_ejecutable(version); }
    println!("Versión {version} desinstalada: servicio {}, ejecutable {}.",
             if desinstalado { "fuera" } else { "no se pudo quitar" },
             if borrado { "borrado" } else { "no borrado" });
    serde_json::json!({"ok": desinstalado && borrado, "version": version,
        "detalle": match (desinstalado, borrado) {
            (true, true) => "servicio desinstalado y ejecutable borrado",
            (true, false) => "servicio desinstalado pero no se pudo borrar el ejecutable",
            (false, true) => "ejecutable borrado pero no se pudo quitar el servicio",
            (false, false) => "no se pudo desinstalar ni borrar el ejecutable",
        }})
}

/// Todas las versiones del agente instaladas en esta máquina: la
/// propia, las del registro de ejecutables, las que tengan servicio
/// (unidad systemd en Linux) y las que se vean como ejecutable en la
/// carpeta del usuario o en la legada. Para desinstalarlo todo al
/// borrar el servidor: no debe quedar ninguna versión corriendo ni
/// ningún ejecutable suelto.
fn versiones_instaladas() -> Vec<String> {
    let mut versiones: Vec<String> = vec![VERSION.to_string()];
    let mut anadir = |v: &str| {
        if version_valida(v) && !versiones.iter().any(|x| x == v) {
            versiones.push(v.to_string());
        }
    };
    for v in leer_registro_ejecutables().keys() { anadir(v); }
    #[cfg(not(windows))]
    if let Ok(entradas) = std::fs::read_dir("/etc/systemd/system") {
        for entrada in entradas.flatten() {
            let nombre = entrada.file_name().to_string_lossy().to_string();
            if let Some(v) = nombre.strip_prefix("farant-agent-")
                .and_then(|resto| resto.strip_suffix(".service")) {
                anadir(v);
            }
        }
    }
    for carpeta in [carpeta_ejecutable(),
                    carpeta_datos().join("bin"),
                    PathBuf::from("/usr/local/bin")] {
        if let Ok(entradas) = std::fs::read_dir(&carpeta) {
            for entrada in entradas.flatten() {
                let nombre = entrada.file_name().to_string_lossy().to_string();
                if let Some(v) = nombre.strip_prefix("farant-agent-")
                    .map(|resto| resto.strip_suffix(".exe").unwrap_or(resto)) {
                    anadir(v);
                }
            }
        }
    }
    versiones
}

/// ¿Es seguro borrar entera esta carpeta de datos? Solo la nuestra:
/// nunca la raíz ni una carpeta ajena si FARANT_DATA_DIR apuntara a
/// otro sitio. Debe llamarse farant (sin importar mayúsculas) o
/// contener ficheros conocidos del agente.
fn carpeta_datos_borrable(carpeta: &std::path::Path) -> bool {
    if carpeta.parent().is_none() { return false; }
    let nombre = carpeta.file_name()
        .map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    nombre.contains("farant")
        || ["farant-agent.json", "ejecutables.json", "historico.sqlite"]
            .iter().any(|f| carpeta.join(f).exists())
        || carpeta.read_dir().map(|mut e| e.next().is_none()).unwrap_or(false)
}

/// Modo --desinstalar-todo (proceso auxiliar desacoplado): quita los
/// servicios de TODAS las versiones, borra todos los ejecutables y
/// borra entera la carpeta de datos (configuración, SQLite con el
/// histórico y credenciales, scripts…), sin dejar nada. Corre fuera
/// del servicio para poder parar también el propio; espera unos
/// segundos a que la respuesta del task salga y reintenta los
/// borrados mientras los procesos de los servicios terminan de
/// salir y sueltan los ficheros.
fn desinstalar_todo() {
    std::thread::sleep(std::time::Duration::from_secs(3));
    registrar_ejecutables_conocidos();
    let versiones = versiones_instaladas();
    // Anotar todas las rutas antes de tocar nada: el registro y las
    // unidades son la única pista de las copias fuera de esta
    // carpeta, y la carpeta de datos se borra al final.
    let mut ejecutables: Vec<PathBuf> = Vec::new();
    for version in &versiones {
        for ruta in rutas_ejecutable_version(version) {
            if ruta.exists() && !ejecutables.contains(&ruta) {
                ejecutables.push(ruta);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if !ejecutables.contains(&exe) { ejecutables.push(exe); }
    }
    // Primero los servicios de las demás versiones y el propio al
    // final: este auxiliar no es el proceso del servicio, así que
    // puede pararlo sin matarse a sí mismo.
    for version in versiones.iter().filter(|v| *v != VERSION) {
        desinstalar_servicio_directo(version);
    }
    desinstalar_servicio_directo(VERSION);
    // Ejecutables: el de esta versión es el que está corriendo como
    // auxiliar, así que en Windows puede estar bloqueado hasta que
    // salgamos; se reintenta y, si aun así queda, un último auxiliar
    // mínimo lo borra tras nuestra salida.
    let quedan = !borrar_ejecutables(&ejecutables);
    let carpeta = carpeta_datos();
    if carpeta.exists() && carpeta_datos_borrable(&carpeta) {
        for intento in 0..60 {
            if std::fs::remove_dir_all(&carpeta).is_ok() || !carpeta.exists() {
                break;
            }
            if intento < 59 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
    if quedan {
        let restantes: Vec<PathBuf> = ejecutables.into_iter()
            .filter(|r| r.exists()).collect();
        #[cfg(windows)]
        {
            let lista = restantes.iter()
                .map(|r| format!("'{}'", r.display().to_string().replace('\'', "''")))
                .collect::<Vec<_>>().join(",");
            let _ = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden",
                       "-Command",
                       &format!("Start-Sleep 3; foreach ($r in @({lista})) {{ for ($i = 0; $i -lt 60 -and (Test-Path -LiteralPath $r); $i++) {{ try {{ Remove-Item -LiteralPath $r -Force -ErrorAction Stop }} catch {{ Start-Sleep 1 }} }} }}")])
                .spawn();
        }
        #[cfg(not(windows))]
        {
            let lista = restantes.iter()
                .map(|r| format!("'{}'", r.display().to_string().replace('\'', "'\\''")))
                .collect::<Vec<_>>().join(" ");
            let guion = format!(
                "sleep 3; for r in {lista}; do i=0; \
                 while [ -e \"$r\" ] && [ $i -lt 60 ]; do rm -f \"$r\"; \
                 i=$((i+1)); [ -e \"$r\" ] && sleep 1; done; done");
            let _ = std::process::Command::new("systemd-run")
                .args(["--collect", "--unit=farant-desinstalar-todo-final",
                       "sh", "-c", &guion])
                .spawn()
                .or_else(|_| std::process::Command::new("sh")
                    .args(["-c", &guion]).spawn());
        }
    }
}

/// Task desinstalar_todo: el servidor se ha borrado en Farant. Se
/// lanza el auxiliar --desinstalar-todo desacoplado (en Linux con
/// systemd-run para salir del cgroup de este servicio, que va a
/// pararse) y se responde enseguida: unos segundos después no queda
/// ni servicio, ni ejecutables, ni configuración, ni SQLite.
fn tarea_desinstalar_todo() -> serde_json::Value {
    let Ok(exe) = std::env::current_exe() else {
        return serde_json::json!({"ok": false,
            "error": "no se encontró el ejecutable del agente"});
    };
    #[cfg(windows)]
    let lanzado = std::process::Command::new(&exe)
        .arg("--desinstalar-todo").spawn();
    #[cfg(not(windows))]
    let lanzado = std::process::Command::new("systemd-run")
        .args(["--collect", "--unit=farant-desinstalar-todo",
               &exe.display().to_string(), "--desinstalar-todo"])
        .spawn()
        .or_else(|_| std::process::Command::new(&exe)
            .arg("--desinstalar-todo").spawn());
    match lanzado {
        Ok(_) => serde_json::json!({"ok": true,
            "detalle": "desinstalación completa lanzada: se quitan todas las versiones, los ejecutables y la carpeta de datos"}),
        Err(e) => serde_json::json!({"ok": false,
            "error": format!("no se pudo lanzar la desinstalación completa: {e}")}),
    }
}

async fn procesar_comando(cfg: &Config,
                          salida: &tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
                          bd: &rusqlite::Connection,
                          sistema: &mut System, usuarios: &Users, _discos: &Disks,
                          servicios: &mut Vec<ServicioMonitorizado>,
                          aplicaciones_guardadas: &mut Vec<AplicacionMonitorizada>,
                          aplicaciones_legado: &mut bool,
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
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": procesos}));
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
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": servicios}));
            }
        }
        Some("accion_servicio") => {
            // Task: parar/arrancar/reiniciar el servicio del sistema
            // de una aplicación monitorizada. En segundo plano: un
            // reinicio puede tardar y no debe bloquear el ciclo.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let nombre = comando.get("nombre").and_then(|v| v.as_str())
                    .unwrap_or("").to_string();
                let accion = comando.get("accion").and_then(|v| v.as_str())
                    .unwrap_or("").to_string();
                let salida = salida.clone();
                tokio::task::spawn_blocking(move || {
                    let resultado = accion_servicio_sistema(&nombre, &accion);
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("monitoring_history") => {
            // Task: histórico del rango pedido desde el SQLite local,
            // compactado a un punto por cubo (minuto en la última hora): valor = media del
            // minuto y maximo = pico dentro de ese minuto, para que
            // la web marque outliers sin traer los puntos de 10 s.
            // Se responde de forma asíncrona con
            // el mismo task_id para que el centro lo conecte con la
            // petición API del usuario que lo pidió.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let (desde, hasta, minutos) = rango_historico(comando);
                let cubo = cubo_historico(minutos);
                let mut series = serde_json::json!({"cpu": [], "ram": [], "disco": []});
                if let Ok(mut stmt) = bd.prepare(
                    "SELECT datetime((CAST(strftime('%s',fecha) AS INTEGER)/?3)*?3,'unixepoch') AS minuto, \
                     avg(cpu), max(cpu), avg(ram), max(ram), avg(disco), max(disco) \
                     FROM metricas WHERE fecha >= ?1 AND fecha <= ?2 GROUP BY minuto ORDER BY minuto") {
                    if let Ok(filas) = stmt.query_map(rusqlite::params![desde, hasta, cubo], |f| {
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
                // Serie por disco: un cuadro por disco en la web.
                let mut por_disco: Vec<serde_json::Value> = Vec::new();
                if let Ok(mut stmt) = bd.prepare(
                    "SELECT montaje, nombre, \
                     datetime((CAST(strftime('%s',fecha) AS INTEGER)/?3)*?3,'unixepoch') AS minuto, \
                     avg(uso), max(uso) FROM discos_historico \
                     WHERE fecha >= ?1 AND fecha <= ?2 GROUP BY montaje, minuto \
                     ORDER BY montaje, minuto") {
                    if let Ok(filas) = stmt.query_map(rusqlite::params![desde, hasta, cubo], |f| {
                        Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                            f.get::<_, String>(2)?, f.get::<_, f64>(3)?,
                            f.get::<_, f64>(4)?))
                    }) {
                        for fila in filas.flatten() {
                            let (montaje, nombre, fecha, uso, uso_max) = fila;
                            let redondea = |v: f64| (v * 10.0).round() / 10.0;
                            if por_disco.last()
                                .map(|d: &serde_json::Value| d["montaje"].as_str() != Some(&montaje))
                                .unwrap_or(true) {
                                por_disco.push(serde_json::json!({
                                    "montaje": montaje, "nombre": nombre, "puntos": []}));
                            }
                            por_disco.last_mut().unwrap()["puntos"].as_array_mut().unwrap()
                                .push(serde_json::json!({"fecha": fecha,
                                    "valor": redondea(uso), "maximo": redondea(uso_max)}));
                        }
                    }
                }
                series["discos"] = serde_json::json!(por_disco);
                println!("Task monitoring_history {task_id}: respondiendo con el histórico de {minutos} minutos.");
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": series}));
            }
        }
        Some("service_history") => {
            // Task: histórico de un servicio del rango pedido desde
            // el SQLite local, compactado a un punto por cubo:
            // valor = media del minuto y maximo = pico dentro de ese
            // minuto, igual que monitoring_history. Solo se trae al
            // abrir el detalle, no en cada ciclo de métricas.
            if let (Some(task_id), Some(servicio_id)) = (
                comando.get("task_id").and_then(|t| t.as_str()),
                comando.get("servicio_id").and_then(|t| t.as_str()),
            ) {
                let (desde, hasta, minutos) = rango_historico(comando);
                let cubo = cubo_historico(minutos);
                let mut series = serde_json::json!({"cpu": [], "ram": []});
                if let Ok(mut stmt) = bd.prepare(
                    "SELECT datetime((CAST(strftime('%s',fecha) AS INTEGER)/?4)*?4,'unixepoch') AS minuto, \
                     avg(cpu), max(cpu), avg(ram_mb), max(ram_mb) FROM servicios_historico \
                     WHERE servicio_id=?1 AND fecha >= ?2 AND fecha <= ?3 \
                     GROUP BY minuto ORDER BY minuto") {
                    if let Ok(filas) = stmt.query_map(rusqlite::params![servicio_id, desde, hasta, cubo], |f| {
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
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": series}));
            }
        }
        Some("set_alias") => {
            // Task: guarda el alias SOLO en el SQLite local y responde
            // para que la API que esperaba confirme al usuario.
            if let Some(servicio_id) = comando.get("servicio_id").and_then(|v| v.as_str()) {
                let alias = comando.get("alias").and_then(|v| v.as_str()).unwrap_or("");
                guardar_alias(bd, servicio_id, alias);
                if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                    let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": {"ok": true, "servicio_id": servicio_id,
                                          "alias": alias.trim()}}));
                }
            }
        }
        Some("listar_contenedores_docker") => {
            // Task: contenedores del demonio local, para elegir
            // cuáles monitorizar al añadir/editar Docker.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = match docker::listar() {
                    Ok(lista) => serde_json::json!({"ok": true,
                        "contenedores": lista}),
                    Err(error) => serde_json::json!({"ok": false,
                        "error": error, "contenedores": []}),
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("set_docker_config") => {
            // Task: guarda la selección de contenedores en la
            // configuración de la aplicación Docker monitorizada.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let servicio_id = comando.get("servicio_id")
                    .and_then(|v| v.as_str()).unwrap_or("");
                let nombres: Vec<String> = comando.get("contenedores")
                    .and_then(|v| v.as_array())
                    .map(|lista| lista.iter()
                        .filter_map(|v| v.as_str())
                        .map(|n| n.trim().to_string())
                        .filter(|n| !n.is_empty() && n.chars().count() <= 128)
                        .take(500).collect())
                    .unwrap_or_default();
                let mut guardado = false;
                if let Some(app) = aplicaciones_guardadas.iter_mut()
                    .find(|a| a.id == servicio_id) {
                    if !app.configuracion.is_object() {
                        app.configuracion = serde_json::json!({});
                    }
                    app.configuracion["contenedores"] =
                        serde_json::json!(nombres);
                    guardado = guardar_aplicacion(bd, app);
                }
                let resultado = if guardado {
                    serde_json::json!({"ok": true, "contenedores": nombres})
                } else {
                    serde_json::json!({"ok": false,
                        "error": "No se encontró la aplicación Docker monitorizada en el agente."})
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("listar_procesos_pm2") => {
            // Task: procesos de PM2, para elegir cuáles
            // monitorizar al añadir/editar PM2.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = match pm2::listar() {
                    Ok(lista) => serde_json::json!({"ok": true,
                        "procesos": lista}),
                    Err(error) => serde_json::json!({"ok": false,
                        "error": error, "procesos": []}),
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("set_pm2_config") => {
            // Task: guarda la selección de procesos en la
            // configuración de la aplicación PM2 monitorizada.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let servicio_id = comando.get("servicio_id")
                    .and_then(|v| v.as_str()).unwrap_or("");
                let nombres: Vec<String> = comando.get("procesos")
                    .and_then(|v| v.as_array())
                    .map(|lista| lista.iter()
                        .filter_map(|v| v.as_str())
                        .map(|n| n.trim().to_string())
                        .filter(|n| !n.is_empty() && n.chars().count() <= 128)
                        .take(500).collect())
                    .unwrap_or_default();
                let mut guardado = false;
                if let Some(app) = aplicaciones_guardadas.iter_mut()
                    .find(|a| a.id == servicio_id) {
                    if !app.configuracion.is_object() {
                        app.configuracion = serde_json::json!({});
                    }
                    app.configuracion["procesos_pm2"] =
                        serde_json::json!(nombres);
                    guardado = guardar_aplicacion(bd, app);
                }
                let resultado = if guardado {
                    serde_json::json!({"ok": true, "procesos": nombres})
                } else {
                    serde_json::json!({"ok": false,
                        "error": "No se encontró la aplicación PM2 monitorizada en el agente."})
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("listar_monitorizados") => {
            // Task: la lista de servicios/aplicaciones que vive en
            // este agente, con los alias locales.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = listar_monitorizados(bd, servicios, aplicaciones_guardadas);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("anadir_monitorizados") => {
            // Task: añade procesos/aplicaciones a la lista local,
            // deduplicando contra lo que ya hubiera.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = match listas_monitorizados(comando) {
                    Ok((procesos, aplicaciones)) => {
                        let (anadidos, anadidas) = anadir_monitorizados(
                            bd, servicios, aplicaciones_guardadas, procesos, aplicaciones);
                        serde_json::json!({"ok": true, "anadidos": anadidos, "anadidas": anadidas})
                    }
                    Err(e) => serde_json::json!({"ok": false, "error": e}),
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("guardar_puntos_aplicacion") => {
            // Task: guarda la configuración de puntos de una
            // aplicación monitorizada en su JSON local.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let id = comando.get("aplicacion_instancia_id")
                    .and_then(|v| v.as_str()).unwrap_or("");
                let puntos = comando.get("puntos").cloned()
                    .unwrap_or(serde_json::Value::Null);
                let mut ok = false;
                for app in aplicaciones_guardadas.iter_mut() {
                    if app.id == id {
                        if !app.configuracion.is_object() {
                            app.configuracion = serde_json::json!({});
                        }
                        app.configuracion["puntos"] = puntos.clone();
                        ok = guardar_aplicacion(bd, app);
                    }
                }
                let resultado = if ok {
                    serde_json::json!({"ok": true})
                } else {
                    serde_json::json!({"ok": false,
                        "error": "no se encontró la aplicación en el agente"})
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("importar_monitorizados") => {
            // Task: migración desde el centro; upsert por id,
            // conservando los ids que traiga cada monitorizado.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = match listas_monitorizados(comando) {
                    Ok((procesos, aplicaciones)) => {
                        let importados = importar_monitorizados(
                            bd, servicios, aplicaciones_guardadas, procesos, aplicaciones);
                        serde_json::json!({"ok": true, "importados": importados})
                    }
                    Err(e) => serde_json::json!({"ok": false, "error": e}),
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_monitorizado") => {
            // Task: borra un proceso o aplicación de la lista local,
            // con su alias e histórico.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = match campo_comando(comando, "servicio_id")
                    .and_then(|v| v.as_str()) {
                    Some(servicio_id) => {
                        let existia = borrar_monitorizado(
                            bd, servicios, aplicaciones_guardadas, servicio_id);
                        println!("Monitorizado {servicio_id} borrado del agente (existía: {existia}).");
                        serde_json::json!({"ok": true, "existia": existia})
                    }
                    None => serde_json::json!({"ok": false, "error": "falta servicio_id"}),
                };
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("olvidar_servicio") => {
            if let Some(servicio_id) = comando.get("servicio_id").and_then(|v| v.as_str()) {
                olvidar_servicio(bd, servicios, aplicaciones_guardadas, servicio_id);
            }
        }
        Some("monitorizar_aplicaciones") => {
            // Flag legado pre-migración: con aplicaciones guardadas
            // en el agente ya no hace falta, pero se sigue aceptando.
            let activas = comando.get("activas").and_then(|v| v.as_bool()).unwrap_or(false);
            if activas != *aplicaciones_legado {
                guardar_aplicaciones_activas(bd, activas);
                *aplicaciones_legado = activas;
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
        Some("actualizar_agente") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = tarea_actualizar_agente(cfg, comando).await;
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("desinstalar_agente") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = tarea_desinstalar_agente(comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("desinstalar_todo") => {
            // El servidor se ha borrado en Farant: desinstalarse por
            // completo (todas las versiones, ejecutables y carpeta
            // de datos con configuración y SQLite).
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = tarea_desinstalar_todo();
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("probar_conexion_bd") => {
            // Task: probar una conexión a base de datos y listar sus
            // bases. En segundo plano: puede tardar hasta 8 s y no
            // debe frenar el bucle de métricas. Las credenciales del
            // task no se registran ni se devuelven.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let conexion = comando.get("conexion").cloned()
                    .unwrap_or(serde_json::Value::Null);
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado = bd::probar_conexion(&conexion).await;
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("guardar_recurso_bd") => {
            // Task: guardar el recurso (credenciales incluidas) solo
            // en el SQLite local del agente.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = bd::guardar_recurso(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("listar_recursos_bd") => {
            // Task: recursos guardados, sin usuario ni contraseña.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = bd::listar_recursos(bd);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_recurso_bd") => {
            // Task: borrar el recurso guardado en el agente.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = bd::borrar_recurso(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("listar_tablas_bd") => {
            // Task: tablas de la base de datos del recurso guardado.
            // La conexión se carga del SQLite local (las credenciales
            // no viajan en el task) y la consulta va en segundo plano
            // para no frenar el bucle de métricas.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                match bd::cargar_recurso(bd, comando) {
                    Ok(conexion) => {
                        let task_id = task_id.to_string();
                        let salida = salida.clone();
                        tokio::spawn(async move {
                            let resultado = bd::listar_tablas(conexion).await;
                            let _ = salida.send(serde_json::json!({
                                "tipo": "task_respuesta", "task_id": task_id,
                                "resultado": resultado}));
                        });
                    }
                    Err(e) => {
                        let resultado = bd::respuesta_error_listar(e);
                        let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
                    }
                }
            }
        }
        Some("esquema_bd") => {
            // Task: esquema completo (tablas/vistas, columnas y
            // relaciones) de la base de datos del recurso guardado.
            // Igual que listar_tablas_bd: carga local de la conexión
            // (las credenciales no viajan en el task) y lectura en
            // segundo plano.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                match bd::cargar_recurso(bd, comando) {
                    Ok(conexion) => {
                        let task_id = task_id.to_string();
                        let salida = salida.clone();
                        tokio::spawn(async move {
                            let resultado = bd::esquema(conexion).await;
                            let _ = salida.send(serde_json::json!({
                                "tipo": "task_respuesta", "task_id": task_id,
                                "resultado": resultado}));
                        });
                    }
                    Err(e) => {
                        let resultado = bd::respuesta_error_esquema(e);
                        let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
                    }
                }
            }
        }
        Some("consultar_tabla_bd") => {
            // Task: una página de filas de una tabla del recurso
            // guardado, de solo lectura. Igual que listar_tablas_bd:
            // carga local y consulta en segundo plano.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let preparada = bd::consulta_desde_json(comando)
                    .and_then(|consulta| {
                        bd::cargar_recurso(bd, comando).map(|conexion| (conexion, consulta))
                    });
                match preparada {
                    Ok((conexion, consulta)) => {
                        let task_id = task_id.to_string();
                        let salida = salida.clone();
                        tokio::spawn(async move {
                            let resultado = bd::consultar_tabla(conexion, consulta).await;
                            let _ = salida.send(serde_json::json!({
                                "tipo": "task_respuesta", "task_id": task_id,
                                "resultado": resultado}));
                        });
                    }
                    Err(e) => {
                        let resultado = bd::respuesta_error_consultar(comando, e);
                        let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
                    }
                }
            }
        }
        Some("actualizar_fila_bd") => {
            // Task: UPDATE de una fila del recurso guardado, validado
            // contra el catálogo y parametrizado. Único task que
            // escribe en la base de datos del cliente. Igual que
            // consultar_tabla_bd: carga local y trabajo en segundo
            // plano; los valores no se registran.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let preparada = bd::actualizacion_desde_json(comando)
                    .and_then(|actualizacion| {
                        bd::cargar_recurso(bd, comando)
                            .map(|conexion| (conexion, actualizacion))
                    });
                match preparada {
                    Ok((conexion, actualizacion)) => {
                        let task_id = task_id.to_string();
                        let salida = salida.clone();
                        tokio::spawn(async move {
                            let resultado =
                                bd::actualizar_fila(conexion, actualizacion).await;
                            let _ = salida.send(serde_json::json!({
                                "tipo": "task_respuesta", "task_id": task_id,
                                "resultado": resultado}));
                        });
                    }
                    Err(e) => {
                        let resultado = bd::respuesta_error_actualizar(e);
                        let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
                    }
                }
            }
        }
        Some("set_log_config") => {
            // Task: guarda la configuración de log SOLO en el SQLite
            // local y responde para que la API confirme al usuario.
            if let Some(servicio_id) = comando.get("servicio_id").and_then(|v| v.as_str()) {
                let config = logs::LogConfig {
                    ubicacion: comando.get("ubicacion").and_then(|v| v.as_str())
                        .unwrap_or("").trim().chars().take(1024).collect(),
                    activo: comando.get("activo").and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    inicios_sesion: comando.get("inicios_sesion")
                        .and_then(|v| v.as_bool()).unwrap_or(false),
                };
                logs::guardar_config(bd, servicio_id, &config);
                for sv in servicios.iter_mut().filter(|sv| sv.id == servicio_id) {
                    sv.log = Some(config.clone());
                }
                for app in aplicaciones_guardadas.iter_mut()
                    .filter(|app| app.id == servicio_id) {
                    app.log = Some(config.clone());
                }
                println!("Configuración de log guardada en el agente para {servicio_id} (activo: {}).",
                         config.activo);
                if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                    let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": {"ok": true, "servicio_id": servicio_id,
                                          "log": config}}));
                }
            }
        }
        Some("comprobar_log") => {
            // Task: ¿existe el fichero de la ubicación escrita (aún
            // sin guardar)? Con *, cuántos siguen la estructura.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let ubicacion = comando.get("ubicacion")
                    .and_then(|v| v.as_str()).unwrap_or("")
                    .trim().chars().take(1024).collect::<String>();
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado = tokio::task::spawn_blocking(move ||
                        logs::comprobar(&ubicacion)).await
                        .unwrap_or_else(|_| serde_json::json!({"ok": false,
                            "existe": false, "patron": false, "cantidad": 0,
                            "error": "no se pudo comprobar el log"}));
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("listar_ficheros_log") => {
            // Task: ficheros que siguen la estructura configurada
            // (ubicación con *), del más reciente al más antiguo.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let servicio_id = comando.get("servicio_id")
                    .and_then(|v| v.as_str()).unwrap_or("").to_string();
                let config = logs::config_de(bd, &servicio_id);
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado = match config {
                        Some(c) if c.activo && !c.ubicacion.trim().is_empty() => {
                            let ubicacion = c.ubicacion.clone();
                            let patron = ubicacion.contains('*');
                            match tokio::task::spawn_blocking(move ||
                                logs::listar_ficheros(&ubicacion)).await {
                                Ok(Ok(ficheros)) => serde_json::json!({
                                    "ok": true, "ubicacion": c.ubicacion,
                                    "patron": patron, "ficheros": ficheros}),
                                Ok(Err(e)) => serde_json::json!({
                                    "ok": false, "error": e,
                                    "ubicacion": c.ubicacion,
                                    "patron": patron, "ficheros": []}),
                                Err(_) => serde_json::json!({"ok": false,
                                    "error": "no se pudo listar el log"}),
                            }
                        }
                        _ => serde_json::json!({"ok": false,
                            "error": "este servicio no tiene el log activado"}),
                    };
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("inicios_sesion_ssh") => {
            // Task: inicios de sesión SSH de la última semana,
            // leídos del log de autenticación de este servidor.
            // Solo si el check está activado en la configuración.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let servicio_id = comando.get("servicio_id")
                    .and_then(|v| v.as_str()).unwrap_or("").to_string();
                let config = logs::config_de(bd, &servicio_id);
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado = match config {
                        Some(c) if c.inicios_sesion => {
                            let ubicacion = c.ubicacion.clone();
                            tokio::task::spawn_blocking(move ||
                                ssh::inicios_sesion(&ubicacion)).await
                                .unwrap_or_else(|_| serde_json::json!({
                                    "ok": false,
                                    "error": "no se pudieron leer los inicios de sesión"}))
                        }
                        _ => serde_json::json!({"ok": false,
                            "error": "la monitorización de inicios de sesión no está activada"}),
                    };
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("conexion_remota") => {
            // Conexión remota SSH/RDP: sesión larga en su propia
            // tarea, sin bloquear la monitorización.
            conexion_remota::procesar(comando, salida);
        }
        Some("ejecutar_herramienta") => {
            // Task: herramienta de diagnóstico manual (ping,
            // webservice, https o telnet) ejecutada desde este servidor.
            // La configuración es la misma que se guardará para la
            // monitorización periódica en herramientas_programadas.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let config = comando.get("config").cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado = herramientas::ejecutar(&config).await;
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("listar_comprobaciones") => {
            // Bloques de la configuración del servidor: solo
            // metadatos y último estado resumido; la configuración
            // y la query no salen de este agente.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = comprobaciones::listar(bd);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("guardar_comprobacion") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = comprobaciones::guardar_herramienta(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_comprobacion") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = comprobaciones::borrar_herramienta(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("guardar_consulta_bd_programada") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = comprobaciones::guardar_consulta(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_consulta_bd_programada") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = comprobaciones::borrar_consulta(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("ejecutar_comprobacion_ahora") => {
            // Ejecutar a petición una comprobación/query en manual
            // (icono de su tarjeta en Monitorización). En segundo
            // plano: puede tardar y no debe frenar el ciclo.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let comando = comando.clone();
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado =
                        comprobaciones::ejecutar_ahora(&comando).await;
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("subir_script") => {
            // Task: subir/modificar un script del cliente. El agente
            // verifica tamaño (1 MB) y checksum SHA-256 antes de
            // guardarlo en su carpeta de scripts.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = scripts::subir(comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_script") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = scripts::borrar(comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("listar_scripts") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = scripts::listar();
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("ejecutar_script") => {
            // Arranca en segundo plano y responde enseguida: el
            // tiempo máximo lo pone el usuario y puede ser largo.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = scripts::ejecutar(comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("matar_script") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = scripts::matar(comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("ver_salida_script") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = scripts::ver_salida(comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("subir_log") => {
            // Task: subir el log por la conexión aparte del enlace
            // que trae el task (con su task_id), nunca por el canal
            // persistente. En segundo plano: una subida grande no
            // frena métricas ni otros tasks.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let task_id = task_id.to_string();
                let servicio_id = comando.get("servicio_id")
                    .and_then(|v| v.as_str()).unwrap_or("").to_string();
                let elegido = comando.get("fichero")
                    .and_then(|v| v.as_str()).map(|t| t.to_string());
                let limite = comando.get("limite_bytes")
                    .and_then(|v| v.as_u64()).unwrap_or(10 * 1024 * 1024)
                    .clamp(1024, 512 * 1024 * 1024);
                let url_subida = comando.get("url_subida")
                    .and_then(|v| v.as_str()).unwrap_or("").to_string();
                let config = logs::config_de(bd, &servicio_id);
                let servidor = cfg.servidor.clone();
                let token = cfg.token.clone();
                let salida = salida.clone();
                tokio::spawn(async move {
                    let resultado = async {
                        let config = config.filter(|c| c.activo
                            && !c.ubicacion.trim().is_empty())
                            .ok_or_else(|| "este servicio no tiene el log activado".to_string())?;
                        let ubicacion = config.ubicacion.clone();
                        let fichero = tokio::task::spawn_blocking(move ||
                            logs::resolver_fichero(&ubicacion,
                                                   elegido.as_deref())).await
                            .map_err(|_| "no se pudo resolver el fichero de log".to_string())??;
                        println!("Task subir_log {task_id}: subiendo {} ({} bytes, límite {limite}).",
                                 fichero.nombre, fichero.tamano);
                        logs::subir_log(&servidor, &token, &url_subida,
                                        &fichero, limite).await
                    }.await;
                    let resultado = match resultado {
                        Ok(r) => r,
                        Err(e) => serde_json::json!({"ok": false, "error": e}),
                    };
                    let _ = salida.send(serde_json::json!({
                        "tipo": "task_respuesta", "task_id": task_id,
                        "resultado": resultado}));
                });
            }
        }
        Some("listar_logs_monitorizados") => {
            // Task: monitores de logs con sus bloques y contadores,
            // todo desde el SQLite local.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = logs::listar_monitores(bd);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("guardar_log_monitorizado") => {
            // Task: crear/actualizar un monitor (fichero o logs de
            // una aplicación). La configuración vive solo aquí.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = logs::guardar_monitor(bd, comando);
                println!("Monitor de logs guardado en el agente (ok: {}).",
                         resultado["ok"]);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_log_monitorizado") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = logs::borrar_monitor(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("guardar_bloque_log") => {
            // Task: crear/actualizar un bloque de búsqueda
            // (alertar / error / acumular) de un monitor.
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = logs::guardar_bloque(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("escanear_log") => {
            // Task: lectura a petición de un monitor de logs
            // (cadencia manual o «Leer ahora»).
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = logs::escanear_manual(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        Some("borrar_bloque_log") => {
            if let Some(task_id) = comando.get("task_id").and_then(|t| t.as_str()) {
                let resultado = logs::borrar_bloque(bd, comando);
                let _ = salida.send(serde_json::json!({"tipo": "task_respuesta", "task_id": task_id, "resultado": resultado}));
            }
        }
        _ => {}
    }
}

async fn enviar_metricas(salida: &tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
                         conectado: &std::sync::atomic::AtomicBool,
                         bd: &rusqlite::Connection,
                         sistema: &mut System, usuarios: &Users, discos: &mut Disks,
                         servicios: &mut Vec<ServicioMonitorizado>,
                         aplicaciones_guardadas: &[AplicacionMonitorizada],
                         aplicaciones_legado: &mut bool) {
    let (cpu, ram, disco, lista_discos) = medir(sistema, discos);
    sistema.refresh_processes(ProcessesToUpdate::All, true);
    let fecha = chrono::Utc::now().to_rfc3339();
    // El historico local se guarda siempre, haya conexion o no.
    let _ = bd.execute(
        "INSERT INTO metricas (fecha, cpu, ram, disco) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![fecha, cpu, ram, disco],
    );
    for d in &lista_discos {
        let _ = bd.execute(
            "INSERT INTO discos_historico (fecha, montaje, nombre, uso, total_bytes, libre_bytes) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![fecha, d.montaje, d.nombre, d.uso,
                              d.total_bytes as i64, d.libre_bytes as i64],
        );
    }
    let datos_servicios = medir_servicios(sistema, usuarios, bd, servicios, &fecha);
    // Monitorización de logs en el mismo ciclo: solo líneas nuevas
    // por desplazamiento. Se escanea haya conexión o no; los
    // contadores y el último evento quedan en el SQLite local y
    // viajan en el siguiente ciclo que conecte.
    logs::escanear(bd);
    if !conectado.load(std::sync::atomic::Ordering::Relaxed) {
        // Sin conexion no se encolan metricas viejas: al reconectar
        // sube el ciclo siguiente, fresco.
        return;
    }
    let mut cuerpo = serde_json::json!({
        "tipo": "metricas",
        "metricas": { "cpu": (cpu * 10.0).round() / 10.0,
                      "ram": (ram * 10.0).round() / 10.0,
                      "disco": (disco * 10.0).round() / 10.0,
                      "discos": lista_discos.iter().map(|d| serde_json::json!({
                          "montaje": d.montaje,
                          "nombre": d.nombre,
                          "sistema_archivos": d.sistema_archivos,
                          "total_bytes": d.total_bytes,
                          "libre_bytes": d.libre_bytes,
                          "uso": (d.uso * 10.0).round() / 10.0
                      })).collect::<Vec<_>>() },
        "servicios": datos_servicios,
        // Alias guardados solo en este agente; el centro los muestra
        // en memoria, no los persiste.
        "alias": cargar_alias(bd),
        // Configuración de logs, igual: solo memoria en el centro.
        "logs": logs::cargar_logs(bd)
    });
    // Monitorización de logs: último evento de cada bloque de
    // alerta/error, bloques de alerta existentes y acumulados.
    // Nunca líneas de log.
    let (eventos_log, bloques_alerta_log, acumulados_log) =
        logs::estado_para_centro(bd);
    cuerpo["ips_locales"] = serde_json::json!(ips_locales());
    cuerpo["logs_eventos"] = eventos_log;
    cuerpo["logs_bloques_alerta"] = bloques_alerta_log;
    cuerpo["acumulados_log"] = acumulados_log;
    // Con aplicaciones monitorizadas, cada ciclo viaja la lista
    // completa de procesos y la de servicios del sistema; el backend
    // hace la correlación y detecta discrepancias entre ambos. La
    // lista de aplicaciones vive en este agente: si hay guardadas,
    // viajan también en cada ciclo. El flag legado sigue activando
    // el envío mientras el centro no haya migrado la lista aquí.
    if *aplicaciones_legado || !aplicaciones_guardadas.is_empty() {
        cuerpo["procesos"] = listar_procesos(sistema, usuarios);
        cuerpo["servicios_sistema"] = listar_servicios_sistema();
        if !aplicaciones_guardadas.is_empty() {
            cuerpo["aplicaciones_monitorizadas"] =
                serde_json::json!(aplicaciones_guardadas);
        }
    }
    // Contenedores Docker seleccionados: su estado en cada ciclo
    // para que el centro detecte caídas y alerte a los 5 minutos.
    if let Some(estado_docker) = docker::estado_para_centro(aplicaciones_guardadas) {
        cuerpo["contenedores_docker"] = estado_docker;
    }
    // Procesos PM2 seleccionados: su estado en cada ciclo para
    // que el centro detecte caídas y alerte a los 5 minutos.
    if let Some(estado_pm2) = pm2::estado_para_centro(aplicaciones_guardadas) {
        cuerpo["procesos_pm2"] = estado_pm2;
    }
    // Scripts programados: su última salida automática en cada
    // ciclo, para Estadísticas. Solo automáticas, nunca manuales;
    // lista vacía si no hay programados (el centro limpia).
    cuerpo["salidas_scripts"] = scripts::salidas_automaticas();
    // Comprobaciones periódicas y queries programadas: solo el
    // estado resumido (y el resultado acotado de la query), nunca
    // destino, cabeceras, cuerpo ni la query.
    cuerpo["comprobaciones"] = comprobaciones::estado_para_centro();
    // Puntos de monitorización por aplicación: valores y estado de
    // los puntos activos, recogidos en este agente.
    cuerpo["puntos_aplicaciones"] =
        puntos::estado_para_centro(bd, aplicaciones_guardadas);
    if salida.send(cuerpo).is_ok() {
        println!("{fecha} CPU {cpu:.1}% RAM {ram:.1}% Disco {disco:.1}% ({} discos)", lista_discos.len());
    }
}

#[cfg(test)]
mod pruebas_accion_servicio {
    use super::*;

    #[test]
    fn nombres_de_servicio_validos_e_invalidos() {
        for valido in ["nginx", "postgresql-x64-16", "MSSQL$INSTANCIA",
                       "postgresql@16-main", "W3SVC", "FileZilla Server",
                       "com.docker.service", "php8.2-fpm"] {
            assert!(nombre_servicio_controlable(valido), "{valido}");
        }
        for invalido in ["", "nginx; rm -rf /", "a'b", "a\"b", "a|b",
                         "a$(b)", "a`b`", "a/b", "a\\b", "a\nb"] {
            assert!(!nombre_servicio_controlable(invalido), "{invalido:?}");
        }
    }

    #[test]
    fn el_propio_agente_no_se_puede_parar() {
        for propio in ["FarantAgent-0.7.38", "farantagent", "farant-agent",
                       "farant-agent-0.7.38", "Farant"] {
            assert!(!nombre_servicio_controlable(propio), "{propio}");
        }
        let r = accion_servicio_sistema("FarantAgent-0.7.38", "parar");
        assert_eq!(r["ok"], false);
    }

    // Prueba real contra systemd: crear antes una unidad desechable
    // farant-prueba-accion.service (ExecStart=/bin/sleep infinity),
    // arrancarla y correr con --ignored. Verificado el 2026-12-22:
    // parar/arrancar/reiniciar y el rechazo de parar lo ya parado.
    #[test]
    #[ignore]
    fn prueba_real_systemd() {
        let r = accion_servicio_sistema("farant-prueba-accion", "parar");
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["estado"], "parado");
        // Parar lo parado se rechaza.
        assert_eq!(accion_servicio_sistema("farant-prueba-accion", "parar")["ok"], false);
        let r = accion_servicio_sistema("farant-prueba-accion", "arrancar");
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["estado"], "corriendo");
        let r = accion_servicio_sistema("farant-prueba-accion", "reiniciar");
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["estado"], "corriendo");
    }

    #[test]
    fn accion_desconocida_y_servicio_inexistente() {
        assert_eq!(accion_servicio_sistema("nginx", "matar")["ok"], false);
        let r = accion_servicio_sistema("servicio-que-no-existe-farant", "parar");
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("ya no existe"));
    }
}

#[cfg(test)]
mod pruebas_rutas {
    use super::*;

    #[test]
    fn la_actualizacion_cae_junto_al_ejecutable_actual() {
        // La carpeta del ejecutable en marcha es la que eligió el
        // usuario: la nueva versión va ahí, no a ProgramData ni a
        // /usr/local/bin.
        let destino = ruta_ejecutable_version("9.9.9");
        assert_eq!(destino.parent(), Some(carpeta_ejecutable().as_path()));
        assert_eq!(destino.file_name().unwrap().to_string_lossy(),
                   nombre_ejecutable("9.9.9"));
        assert_ne!(destino, ruta_ejecutable_legado("9.9.9"));
    }

    #[test]
    fn la_propia_version_es_este_ejecutable() {
        assert_eq!(ruta_ejecutable_existente(VERSION),
                   std::env::current_exe().unwrap());
    }

    #[test]
    fn se_lee_la_ruta_del_servicio_en_linux_y_windows() {
        // En Linux la copia que corría podía estar en /usr/local/bin
        // y la de la carpeta del usuario en otro sitio: hay que
        // conocer ambas para no dejar residuo al borrar.
        assert_eq!(
            extraer_ruta_execstart(
                "[Service]\nExecStart=\"/opt/farant-agent/farant-agent-0.7.9\" --servicio\n"),
            Some(PathBuf::from("/opt/farant-agent/farant-agent-0.7.9")));
        assert_eq!(
            extraer_ruta_binpath_windows(
                "        BINARY_PATH_NAME   : \"C:\\ProgramData\\Farant\\bin\\farant-agent-0.7.9.exe\" --servicio\n"),
            Some(PathBuf::from("C:\\ProgramData\\Farant\\bin\\farant-agent-0.7.9.exe")));
    }

    #[test]
    fn borrar_ejecutables_borra_todas_las_copias() {
        let carpeta = std::env::temp_dir()
            .join(format!("farant-prueba-borrado-{}", std::process::id()));
        let _ = std::fs::create_dir_all(carpeta.join("usuario"));
        let _ = std::fs::create_dir_all(carpeta.join("legada"));
        let copias = vec![
            carpeta.join("usuario/farant-agent-9.9.9"),
            carpeta.join("legada/farant-agent-9.9.9"),
        ];
        for copia in &copias { std::fs::write(copia, b"x").unwrap(); }
        let otra = carpeta.join("usuario/farant-agent-9.9.8");
        std::fs::write(&otra, b"x").unwrap();
        assert!(borrar_ejecutables(&copias));
        assert!(copias.iter().all(|c| !c.exists()));
        assert!(otra.exists(), "no se tocan otras versiones");
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn la_carpeta_de_datos_solo_se_borra_si_es_la_nuestra() {
        // Al borrar el servidor se borra entera la carpeta de datos,
        // pero nunca una carpeta ajena si FARANT_DATA_DIR apuntara a
        // otro sitio, ni mucho menos la raíz.
        assert!(carpeta_datos_borrable(
            std::path::Path::new("/etc/farant")));
        assert!(carpeta_datos_borrable(
            std::path::Path::new("C:\\ProgramData\\Farant")));
        assert!(!carpeta_datos_borrable(std::path::Path::new("/")));
        let ajena = std::env::temp_dir()
            .join(format!("carpeta-ajena-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&ajena);
        std::fs::write(ajena.join("documento.txt"), b"x").unwrap();
        assert!(!carpeta_datos_borrable(&ajena));
        std::fs::write(ajena.join("historico.sqlite"), b"x").unwrap();
        assert!(carpeta_datos_borrable(&ajena),
            "con ficheros del agente dentro sí es la nuestra");
        let _ = std::fs::remove_dir_all(&ajena);
    }

    /// Escenario real de Linux (19 dic 2026): la versión a borrar
    /// vivía en /usr/local/bin (de ahí corría su servicio) y también
    /// en la carpeta donde el usuario puso el ejecutable al
    /// instalar; al borrarla solo desaparecía una copia. Ignorada
    /// por defecto porque toca /etc/systemd/system y /usr/local/bin;
    /// se ejecuta a mano como root.
    #[cfg(not(windows))]
    #[test]
    #[ignore]
    fn desinstalar_borra_la_copia_de_la_carpeta_del_usuario_y_la_legada() {
        let version = "9.9.9";
        let carpeta_usuario = std::env::temp_dir()
            .join(format!("farant-prueba-usuario-{}", std::process::id()));
        let datos = std::env::temp_dir()
            .join(format!("farant-prueba-datos-{}", std::process::id()));
        std::fs::create_dir_all(&carpeta_usuario).unwrap();
        std::fs::create_dir_all(&datos).unwrap();
        std::env::set_var("FARANT_DATA_DIR", &datos);
        let copia_usuario = carpeta_usuario.join(nombre_ejecutable(version));
        let copia_legada = ruta_ejecutable_legado(version);
        let unidad = format!("/etc/systemd/system/farant-agent-{version}.service");
        // Ejecutable de mentira: su --uninstall quita la unidad.
        let guion = format!("#!/bin/sh\nrm -f {unidad}\nexit 0\n");
        for copia in [&copia_usuario, &copia_legada] {
            std::fs::write(copia, &guion).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(copia,
                std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(&unidad, format!(
            "[Service]\nExecStart=\"{}\" --servicio\n", copia_legada.display())).unwrap();
        // La copia de la carpeta del usuario consta en el registro,
        // como la anotó esa versión al instalarse/arrancar.
        registrar_ejecutable(version, &copia_usuario);

        let resultado = tarea_desinstalar_agente(
            &serde_json::json!({"version": version}));

        assert_eq!(resultado["ok"], true, "resultado: {resultado}");
        assert!(!copia_usuario.exists(), "residuo en la carpeta del usuario");
        assert!(!copia_legada.exists(), "residuo en la carpeta legada");
        assert!(!std::path::Path::new(&unidad).exists(), "unidad huérfana");
        let _ = std::fs::remove_dir_all(&carpeta_usuario);
        let _ = std::fs::remove_dir_all(&datos);
    }

    #[cfg(not(windows))]
    #[test]
    fn la_unidad_systemd_apunta_a_la_carpeta_elegida() {
        let unidad = unidad_systemd(
            std::path::Path::new("/home/usuario/mis cosas/farant-agent-0.7.10"));
        assert!(unidad.contains(
            "ExecStart=\"/home/usuario/mis cosas/farant-agent-0.7.10\" --servicio"));
        assert!(!unidad.contains("/usr/local/bin"));
    }
}

#[cfg(test)]
mod pruebas_monitorizados {
    use super::*;

    fn bd_en_memoria() -> rusqlite::Connection {
        let bd = rusqlite::Connection::open_in_memory().unwrap();
        crear_tablas(&bd);
        bd
    }

    fn proceso(id: &str, nombre: &str, exe: &str, usuario: &str)
        -> ServicioMonitorizado {
        ServicioMonitorizado {
            id: id.into(), nombre: nombre.into(),
            exe: exe.into(), usuario: usuario.into(), log: None,
        }
    }

    fn aplicacion(id: &str, nombre: &str, aplicacion_id: &str)
        -> AplicacionMonitorizada {
        AplicacionMonitorizada {
            id: id.into(), nombre: nombre.into(),
            configuracion: serde_json::json!({
                "aplicacion_id": aplicacion_id,
                "procesos": ["postgres"],
            }),
            log: None,
        }
    }

    #[test]
    fn anadir_deduplica_procesos_y_aplicaciones_y_persiste() {
        let bd = bd_en_memoria();
        let (mut servicios, mut aplicaciones) = (Vec::new(), Vec::new());
        let (anadidos, anadidas) = anadir_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![
                proceso("p1", "nginx", "/usr/sbin/nginx", "www-data"),
                // Mismo proceso con otras mayúsculas: duplicado.
                proceso("p2", "NGINX", "/USR/SBIN/NGINX", "WWW-DATA"),
                proceso("p3", "nginx", "/usr/sbin/nginx", "root"),
            ],
            vec![
                aplicacion("a1", "PostgreSQL", "postgresql"),
                // Misma aplicación reconocida con otro id: duplicada.
                aplicacion("a2", "PostgreSQL otra vez", "PostgreSQL"),
                aplicacion("a3", "Redis", "redis"),
            ]);
        assert_eq!((anadidos, anadidas), (2, 2));
        assert_eq!(servicios.len(), 2);
        assert_eq!(aplicaciones.len(), 2);

        // Persistido: al recargar (reinicio del agente) sigue ahí,
        // con la configuración JSON intacta.
        assert_eq!(cargar_servicios(&bd).len(), 2);
        let recargadas = cargar_aplicaciones(&bd);
        assert_eq!(recargadas.len(), 2);
        let postgres = recargadas.iter().find(|a| a.id == "a1").unwrap();
        assert_eq!(postgres.configuracion["aplicacion_id"], "postgresql");
        assert_eq!(postgres.configuracion["procesos"][0], "postgres");

        // Reañadir lo mismo no añade nada.
        let (anadidos, anadidas) = anadir_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![proceso("p9", "Nginx", "/usr/sbin/nginx", "www-data")],
            vec![aplicacion("a9", "PostgreSQL", "postgresql")]);
        assert_eq!((anadidos, anadidas), (0, 0));
        assert_eq!(cargar_servicios(&bd).len(), 2);
        assert_eq!(cargar_aplicaciones(&bd).len(), 2);
    }

    #[test]
    fn importar_hace_upsert_por_id_conservando_ids() {
        let bd = bd_en_memoria();
        let (mut servicios, mut aplicaciones) = (Vec::new(), Vec::new());
        let importados = importar_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![proceso("p1", "nginx", "/usr/sbin/nginx", "www-data")],
            vec![aplicacion("a1", "PostgreSQL", "postgresql")]);
        assert_eq!(importados, 2);

        // Segunda migración con los mismos ids y datos cambiados:
        // actualiza en sitio, no duplica.
        let importados = importar_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![proceso("p1", "nginx-renombrado", "/usr/sbin/nginx", "www-data"),
                 proceso("p2", "redis-server", "/usr/bin/redis-server", "redis")],
            vec![aplicacion("a1", "PostgreSQL 16", "postgresql")]);
        assert_eq!(importados, 3);
        assert_eq!(servicios.len(), 2);
        assert_eq!(aplicaciones.len(), 1);
        assert_eq!(servicios.iter().find(|s| s.id == "p1").unwrap().nombre,
                   "nginx-renombrado");
        assert_eq!(aplicaciones[0].nombre, "PostgreSQL 16");
        assert_eq!(cargar_servicios(&bd).len(), 2);
        assert_eq!(cargar_aplicaciones(&bd)[0].nombre, "PostgreSQL 16");
    }

    #[test]
    fn historico_rangos_y_cubos() {
        assert_eq!(cubo_historico(60), 60);
        assert_eq!(cubo_historico(1_440), 600);
        assert_eq!(cubo_historico(10_080), 3_600);
        assert_eq!(cubo_historico(43_200), 21_600);
        assert_eq!(cubo_historico(525_600), 86_400);
        assert_eq!(cubo_historico(0), 86_400);
        assert_eq!(minutos_historico(&serde_json::json!({"minutos": 0})), 0);
        assert_eq!(minutos_historico(&serde_json::json!({})), 60);
        assert!(desde_historico(0).starts_with("1970-"));
        // Filtro por fecha y hora: desde/hasta mandan sobre minutos.
        let (desde, hasta, minutos) = rango_historico(
            &serde_json::json!({"desde": 1_700_000_000, "hasta": 1_700_086_400, "minutos": 60}));
        assert!(desde.starts_with("2023-11-14"));
        assert!(hasta.starts_with("2023-11-15"));
        assert_eq!(minutos, 1_440);
        // Sin desde/hasta, el formato antiguo de minutos.
        let (_, _, minutos) = rango_historico(&serde_json::json!({"minutos": 120}));
        assert_eq!(minutos, 120);
    }

    #[test]
    fn borrar_quita_proceso_y_aplicacion_con_alias_e_historico() {
        let bd = bd_en_memoria();
        let (mut servicios, mut aplicaciones) = (Vec::new(), Vec::new());
        anadir_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![proceso("p1", "nginx", "/usr/sbin/nginx", "www-data")],
            vec![aplicacion("a1", "PostgreSQL", "postgresql")]);
        guardar_alias(&bd, "a1", "La base de datos");
        bd.execute(
            "INSERT INTO servicios_historico \
             (servicio_id, fecha, cpu, ram_mb, instancias, estado) \
             VALUES ('a1', '2026-12-20T00:00:00Z', 1.0, 10.0, 1, 'activo')",
            []).unwrap();

        assert!(borrar_monitorizado(&bd, &mut servicios, &mut aplicaciones, "a1"));
        assert!(aplicaciones.is_empty());
        assert!(cargar_aplicaciones(&bd).is_empty());
        assert_eq!(cargar_alias(&bd), serde_json::json!({}));
        let historico: i64 = bd.query_row(
            "SELECT count(*) FROM servicios_historico WHERE servicio_id='a1'",
            [], |f| f.get(0)).unwrap();
        assert_eq!(historico, 0);

        assert!(borrar_monitorizado(&bd, &mut servicios, &mut aplicaciones, "p1"));
        assert!(servicios.is_empty());
        assert!(cargar_servicios(&bd).is_empty());

        // Borrar lo que no existe: existia = false, sin error.
        assert!(!borrar_monitorizado(&bd, &mut servicios, &mut aplicaciones, "p1"));
        assert!(!borrar_monitorizado(&bd, &mut servicios, &mut aplicaciones, "no-existe"));
    }

    #[test]
    fn olvidar_servicio_tambien_borra_la_aplicacion() {
        let bd = bd_en_memoria();
        let (mut servicios, mut aplicaciones) = (Vec::new(), Vec::new());
        anadir_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![],
            vec![aplicacion("a1", "PostgreSQL", "postgresql")]);
        olvidar_servicio(&bd, &mut servicios, &mut aplicaciones, "a1");
        assert!(aplicaciones.is_empty());
        assert!(cargar_aplicaciones(&bd).is_empty());
    }

    #[test]
    fn listar_devuelve_servicios_aplicaciones_y_alias() {
        let bd = bd_en_memoria();
        let (mut servicios, mut aplicaciones) = (Vec::new(), Vec::new());
        anadir_monitorizados(
            &bd, &mut servicios, &mut aplicaciones,
            vec![proceso("p1", "nginx", "/usr/sbin/nginx", "www-data")],
            vec![aplicacion("a1", "PostgreSQL", "postgresql")]);
        guardar_alias(&bd, "p1", "El servidor web");

        let lista = listar_monitorizados(&bd, &servicios, &aplicaciones);
        assert_eq!(lista["servicios"][0]["id"], "p1");
        assert_eq!(lista["servicios"][0]["nombre"], "nginx");
        assert_eq!(lista["servicios"][0]["exe"], "/usr/sbin/nginx");
        assert_eq!(lista["servicios"][0]["usuario"], "www-data");
        assert_eq!(lista["aplicaciones"][0]["id"], "a1");
        assert_eq!(lista["aplicaciones"][0]["nombre"], "PostgreSQL");
        assert_eq!(lista["aplicaciones"][0]["configuracion"]["aplicacion_id"],
                   "postgresql");
        assert_eq!(lista["alias"]["p1"], "El servidor web");
    }
}
