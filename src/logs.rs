// Logs por servicio/aplicación: la configuración (ubicación y si se
// lee) vive SOLO en el SQLite del agente, como el alias y la lista a
// monitorizar. El contenido del log tampoco pasa por el canal
// persistente: cuando el usuario lo pide, el centro crea un task con
// un enlace de subida aparte que lleva el task_id, y el agente sube
// el fichero por esa conexión separada, autenticándose con el mismo
// token del canal. Así una subida grande no retrasa las métricas ni
// los tasks de otros usuarios que miren el mismo servidor.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct LogConfig {
    #[serde(default)]
    pub ubicacion: String,
    #[serde(default)]
    pub activo: bool,
    /// Solo OpenSSH: monitorizar inicios de sesión (correctos y
    /// fallidos) en el detalle. Vive aquí, en el agente.
    #[serde(default)]
    pub inicios_sesion: bool,
}

/// Todas las configuraciones de log guardadas, por id de
/// servicio/aplicación: {id: {ubicacion, activo}}.
pub fn cargar_logs(bd: &rusqlite::Connection) -> serde_json::Value {
    let mut mapa = serde_json::Map::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT servicio_id, ubicacion, activo, inicios_sesion FROM logs_local") {
        if let Ok(filas) = stmt.query_map([], |f| Ok((
            f.get::<_, String>(0)?, f.get::<_, String>(1)?,
            f.get::<_, i64>(2)?, f.get::<_, i64>(3)?))) {
            for fila in filas.flatten() {
                mapa.insert(fila.0, serde_json::json!({
                    "ubicacion": fila.1, "activo": fila.2 != 0,
                    "inicios_sesion": fila.3 != 0 }));
            }
        }
    }
    serde_json::Value::Object(mapa)
}

pub fn config_de(bd: &rusqlite::Connection, servicio_id: &str)
    -> Option<LogConfig> {
    bd.query_row(
        "SELECT ubicacion, activo, inicios_sesion FROM logs_local WHERE servicio_id=?1",
        rusqlite::params![servicio_id],
        |f| Ok(LogConfig { ubicacion: f.get(0)?,
                           activo: f.get::<_, i64>(1)? != 0,
                           inicios_sesion: f.get::<_, i64>(2)? != 0 })).ok()
}

/// Guarda la configuración; sin ubicación y desactivada, se borra la
/// fila (no queda nada que recordar).
pub fn guardar_config(bd: &rusqlite::Connection, servicio_id: &str,
                      config: &LogConfig) {
    let ubicacion = config.ubicacion.trim();
    if ubicacion.is_empty() && !config.activo && !config.inicios_sesion {
        borrar_config(bd, servicio_id);
        return;
    }
    let _ = bd.execute(
        "INSERT OR REPLACE INTO logs_local (servicio_id, ubicacion, activo, inicios_sesion) \
         VALUES (?1,?2,?3,?4)",
        rusqlite::params![servicio_id, ubicacion,
                          if config.activo { 1 } else { 0 },
                          if config.inicios_sesion { 1 } else { 0 }]);
}

pub fn borrar_config(bd: &rusqlite::Connection, servicio_id: &str) {
    let _ = bd.execute("DELETE FROM logs_local WHERE servicio_id=?1",
        rusqlite::params![servicio_id]);
}

/// ~ al principio se expande a la carpeta del usuario del agente
/// (p. ej. ~/.pm2/logs/*.log).
fn expandir_tilde(ruta: &str) -> String {
    if let Some(resto) = ruta.strip_prefix("~/").or_else(|| ruta.strip_prefix("~\\")) {
        let casa = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        if !casa.is_empty() {
            return format!("{casa}/{resto}");
        }
    }
    ruta.to_string()
}

fn normalizar(ruta: &str) -> String {
    expandir_tilde(ruta.trim()).replace('\\', "/")
}

/// ¿Encaja un nombre en un patrón con *? Sin distinguir mayúsculas
/// en Windows, distinguiéndolas en Linux.
fn componente_coincide(patron: &str, nombre: &str) -> bool {
    let (p, n) = if cfg!(windows) {
        (patron.to_lowercase(), nombre.to_lowercase())
    } else {
        (patron.to_string(), nombre.to_string())
    };
    if !p.contains('*') { return p == n; }
    let partes: Vec<&str> = p.split('*').collect();
    if !n.starts_with(partes[0]) { return false; }
    if !n.ends_with(partes[partes.len() - 1]) { return false; }
    let mut resto = &n[partes[0].len()..];
    for parte in &partes[1..partes.len() - 1] {
        match resto.find(parte) {
            Some(pos) => resto = &resto[pos + parte.len()..],
            None => return false,
        }
    }
    true
}

/// ¿Encaja la ruta completa en la ubicación configurada? El * vale
/// en cualquier componente (carpeta o nombre), pero no cruza
/// separadores: /var/log/app-*.log no casa /var/log/sub/app-1.log.
pub fn ruta_coincide(ubicacion: &str, ruta: &str) -> bool {
    let patron = normalizar(ubicacion);
    let candidata = normalizar(ruta);
    let pp: Vec<&str> = patron.split('/').collect();
    let cp: Vec<&str> = candidata.split('/').collect();
    pp.len() == cp.len()
        && pp.iter().zip(cp.iter()).all(|(p, c)| componente_coincide(p, c))
}

#[derive(Serialize, Clone)]
pub struct FicheroLog {
    pub ruta: String,
    pub nombre: String,
    pub tamano: u64,
    /// Modificación en segundos Unix, para ordenar y mostrar.
    pub modificado: i64,
}

/// Ficheros que siguen la estructura de la ubicación (con * en
/// cualquier componente), del más reciente al más antiguo. Sin *,
/// el propio fichero si existe.
pub fn listar_ficheros(ubicacion: &str) -> Result<Vec<FicheroLog>, String> {
    let patron = normalizar(ubicacion);
    if patron.is_empty() {
        return Err("no hay ubicación de log configurada".into());
    }
    // Prefijo fijo hasta el primer componente con *: desde ahí se
    // recorre carpeta a carpeta casando componentes.
    let componentes: Vec<&str> = patron.split('/').collect();
    let mut actuales: Vec<PathBuf> = vec![PathBuf::new()];
    let mut inicio = 0;
    // Raíz: "/" en Linux, "C:" en Windows.
    if componentes.first() == Some(&"") {
        actuales = vec![PathBuf::from("/")];
        inicio = 1;
    } else if componentes.first().map(|c| c.ends_with(':')).unwrap_or(false) {
        actuales = vec![PathBuf::from(format!("{}\\", componentes[0]))];
        inicio = 1;
    }
    for (i, componente) in componentes.iter().enumerate().skip(inicio) {
        let ultimo = i == componentes.len() - 1;
        let mut siguientes: Vec<PathBuf> = Vec::new();
        if !componente.contains('*') {
            for base in &actuales {
                siguientes.push(base.join(componente));
            }
        } else {
            for base in &actuales {
                let carpeta = if base.as_os_str().is_empty() {
                    Path::new(".")
                } else { base.as_path() };
                if let Ok(entradas) = std::fs::read_dir(carpeta) {
                    for entrada in entradas.flatten() {
                        let nombre = entrada.file_name()
                            .to_string_lossy().to_string();
                        if componente_coincide(componente, &nombre) {
                            siguientes.push(base.join(&nombre));
                        }
                    }
                }
            }
        }
        // Solo carpetas para seguir bajando; en el último componente,
        // solo ficheros.
        actuales = siguientes.into_iter().filter(|r| {
            if ultimo { r.is_file() } else { r.is_dir() }
        }).collect();
        if actuales.is_empty() { break; }
        if actuales.len() > 2000 { actuales.truncate(2000); }
    }
    let mut ficheros: Vec<FicheroLog> = actuales.iter().filter_map(|ruta| {
        let datos = std::fs::metadata(ruta).ok()?;
        if !datos.is_file() { return None; }
        let modificado = datos.modified().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64).unwrap_or(0);
        Some(FicheroLog {
            ruta: ruta.to_string_lossy().to_string(),
            nombre: ruta.file_name().map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| ruta.to_string_lossy().to_string()),
            tamano: datos.len(),
            modificado,
        })
    }).collect();
    ficheros.sort_by(|a, b| b.modificado.cmp(&a.modificado)
        .then(a.nombre.cmp(&b.nombre)));
    ficheros.truncate(200);
    Ok(ficheros)
}

/// Fichero concreto a leer: el elegido de la lista (debe seguir la
/// estructura configurada, no vale cualquier ruta) o, sin elección,
/// el más reciente de los que encajan.
pub fn resolver_fichero(ubicacion: &str, elegido: Option<&str>)
    -> Result<FicheroLog, String> {
    if let Some(ruta) = elegido.filter(|r| !r.trim().is_empty()) {
        if !ruta_coincide(ubicacion, ruta) {
            return Err("ese fichero no sigue la estructura del log configurado".into());
        }
        let ruta_buf = PathBuf::from(normalizar(ruta));
        let datos = std::fs::metadata(&ruta_buf)
            .map_err(|_| format!("no se encuentra el fichero {ruta}"))?;
        if !datos.is_file() {
            return Err(format!("{ruta} no es un fichero"));
        }
        let modificado = datos.modified().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64).unwrap_or(0);
        return Ok(FicheroLog {
            ruta: ruta_buf.to_string_lossy().to_string(),
            nombre: ruta_buf.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| ruta.to_string()),
            tamano: datos.len(),
            modificado,
        });
    }
    let ficheros = listar_ficheros(ubicacion)?;
    ficheros.into_iter().next().ok_or_else(||
        format!("no se ha encontrado ningún fichero en {ubicacion}"))
}

/// Comprobación de una ubicación aún sin guardar (icono de chequeo
/// al añadir/editar): si el fichero existe o, con *, cuántos
/// ficheros siguen esa estructura. No lee contenido.
pub fn comprobar(ubicacion: &str) -> serde_json::Value {
    let patron = ubicacion.contains('*');
    if ubicacion.trim().is_empty() {
        return serde_json::json!({"ok": true, "existe": false,
            "patron": patron, "cantidad": 0});
    }
    match listar_ficheros(ubicacion) {
        Ok(ficheros) => serde_json::json!({"ok": true,
            "existe": !ficheros.is_empty(), "patron": patron,
            "cantidad": ficheros.len()}),
        Err(e) => serde_json::json!({"ok": false, "existe": false,
            "patron": patron, "cantidad": 0, "error": e}),
    }
}

/// Porcentaje-codifica un valor para una cabecera HTTP (el nombre
/// del fichero puede llevar espacios o acentos).
fn codificar_cabecera(texto: &str) -> String {
    texto.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' =>
            (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// Sube el log por la conexión aparte: POST al enlace que mandó el
/// centro (con el task_id en la ruta) y el mismo token del canal
/// persistente en la cabecera. Si el fichero pasa del límite se
/// manda solo el final (lo más reciente); el centro y la web saben
/// por las cabeceras el tamaño total y si va cortado.
pub async fn subir_log(servidor: &str, token: &str, url_subida: &str,
                       fichero: &FicheroLog, limite_bytes: u64)
    -> Result<serde_json::Value, String> {
    // El enlace debe ser del propio centro: el token no sale a
    // ningún otro sitio aunque el task viniera manipulado.
    let url = if let Some(resto) = url_subida.strip_prefix('/') {
        format!("{}/{resto}", servidor.trim_end_matches('/'))
    } else if url_subida.starts_with(&format!("{}/", servidor.trim_end_matches('/'))) {
        url_subida.to_string()
    } else {
        return Err("enlace de subida no válido".into());
    };
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut archivo = tokio::fs::File::open(&fichero.ruta).await
        .map_err(|e| format!("no se pudo abrir {}: {e}", fichero.nombre))?;
    let total = archivo.metadata().await.map(|m| m.len())
        .unwrap_or(fichero.tamano);
    let inicio = total.saturating_sub(limite_bytes);
    let truncado = inicio > 0;
    if truncado {
        archivo.seek(std::io::SeekFrom::Start(inicio)).await
            .map_err(|e| format!("no se pudo leer {}: {e}", fichero.nombre))?;
    }
    let a_enviar = total - inicio;
    // En trozos de 64 KB, sin cargar el fichero en memoria. Si va
    // cortado, la primera línea parcial se descarta.
    struct Estado {
        archivo: tokio::fs::File,
        saltar_parcial: bool,
    }
    let flujo = futures_util::stream::unfold(
        Estado { archivo, saltar_parcial: truncado }, |mut estado| async move {
            let mut bufer = vec![0u8; 65536];
            match estado.archivo.read(&mut bufer).await {
                Ok(0) => None,
                Ok(n) => {
                    bufer.truncate(n);
                    if estado.saltar_parcial {
                        estado.saltar_parcial = false;
                        if let Some(pos) = bufer.iter().position(|b| *b == b'\n') {
                            bufer.drain(..=pos);
                        }
                    }
                    Some((Ok::<bytes::Bytes, std::io::Error>(
                        bytes::Bytes::from(bufer)), estado))
                }
                Err(e) => Some((Err(e), estado)),
            }
        });
    let cliente = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build().unwrap_or_else(|_| reqwest::Client::new());
    let respuesta = cliente.post(&url)
        .header("x-farant-token", token)
        .header("x-farant-log-nombre", codificar_cabecera(&fichero.nombre))
        .header("x-farant-log-ruta", codificar_cabecera(&fichero.ruta))
        .header("x-farant-log-tamano-total", total.to_string())
        .header("x-farant-log-bytes", a_enviar.to_string())
        .header("x-farant-log-truncado", if truncado { "1" } else { "0" })
        .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(reqwest::Body::wrap_stream(flujo))
        .send().await
        .map_err(|e| format!("no se pudo subir el log: {e}"))?;
    if !respuesta.status().is_success() {
        return Err(format!("el centro rechazó la subida del log ({})",
                           respuesta.status()));
    }
    Ok(serde_json::json!({
        "ok": true, "nombre": fichero.nombre, "ruta": fichero.ruta,
        "tamano_total": total, "bytes_enviados": a_enviar,
        "truncado": truncado,
    }))
}

// ===== Monitorización de logs =====
// Además del visor, el agente vigila ficheros de log buscando los
// textos configurados en «bloques»: cada bloque, al aparecer su
// texto en una línea nueva, alerta (warning), pone el servidor en
// error o acumula un contador. Como el resto, la configuración, las
// posiciones de lectura y los contadores viven SOLO en el SQLite
// local; al centro solo viaja el evento (bloque, recuento, hora),
// nunca la línea del log.
//
// La lectura es por desplazamiento: de cada fichero se guarda su
// identidad y hasta dónde se leyó, y en cada ciclo de métricas solo
// se leen las líneas nuevas. Si el fichero se trunca (tamaño menor
// que el desplazamiento) o cambia de identidad (rotación), se
// empieza del principio del nuevo. Al crear el monitor se siembran
// las posiciones al final de los ficheros que ya existen, para no
// alertar por el histórico; un fichero que aparece después (el
// rotado nuevo) se lee desde el principio.

/// Tope de lectura por fichero y ciclo: un log que crece de golpe no
/// bloquea el canal; lo que sobre se lee en el ciclo siguiente.
const TOPE_LECTURA_CICLO: u64 = 4 * 1024 * 1024;
/// Tope global por monitor y escaneo: con un patrón que casa 200
/// ficheros, 4 MB por fichero serían cientos de MB en memoria de
/// una vez. Lo que pase del tope se lee en el siguiente escaneo
/// (las posiciones de esos ficheros no avanzan).
const TOPE_LECTURA_MONITOR: u64 = 8 * 1024 * 1024;

/// ¿Es un fichero comprimido/rotado binario? En el escaneo de
/// bloques se excluye: leer un .gz como texto no encuentra nada y
/// solo gasta memoria y CPU. El visor de logs sí puede abrirlo si
/// el usuario lo elige (verá binario, pero es su elección).
fn es_comprimido(ruta: &str) -> bool {
    let baja = ruta.to_lowercase();
    [".gz", ".xz", ".bz2", ".zst", ".zip", ".7z", ".lz4", ".br"]
        .iter().any(|ext| baja.ends_with(ext))
}
const MAX_MONITORES: i64 = 100;
const MAX_BLOQUES_POR_MONITOR: i64 = 100;

fn generar_id() -> String {
    static CONTADOR: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    let n = CONTADOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("log-{nanos:x}-{}-{n}", std::process::id())
}

fn ahora() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn texto_campo(comando: &serde_json::Value, clave: &str, max: usize) -> String {
    comando.get(clave).and_then(|v| v.as_str()).unwrap_or("")
        .trim().chars().take(max).collect()
}

fn error_json(mensaje: &str) -> serde_json::Value {
    serde_json::json!({"ok": false, "error": mensaje})
}

/// Identidad del fichero para detectar rotación: dispositivo e
/// inodo en Unix; en Windows, la fecha de creación (un fichero
/// rotado es un fichero nuevo, con otra creación).
fn identidad_fichero(ruta: &Path) -> String {
    let Ok(datos) = std::fs::metadata(ruta) else { return String::new() };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", datos.dev(), datos.ino())
    }
    #[cfg(windows)]
    {
        datos.created().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| format!("creado:{}", d.as_nanos()))
            .unwrap_or_default()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = datos;
        String::new()
    }
}

struct MonitorLog {
    id: String,
    tipo: String,
    ubicacion: String,
    servicio_id: Option<String>,
    nombre_servicio: String,
    /// Cadencia de lectura: «ciclo» (cada ciclo de métricas) o
    /// «intervalo» (cada intervalo_seg segundos, comprobado en
    /// cada ciclo contra ultima_ejecucion, como las comprobaciones).
    programacion_tipo: String,
    intervalo_seg: i64,
    ultima_ejecucion: Option<String>,
}

/// Columnas añadidas después (cadencia del monitor y regexp del
/// bloque): en bases ya creadas se añaden al vuelo.
fn asegurar_columnas(bd: &rusqlite::Connection) {
    for (tabla, columna, definicion) in [
        ("logs_monitorizados", "programacion_tipo",
         "TEXT NOT NULL DEFAULT 'ciclo'"),
        ("logs_monitorizados", "intervalo_seg",
         "INTEGER NOT NULL DEFAULT 300"),
        ("logs_monitorizados", "ultima_ejecucion", "TEXT"),
        ("logs_bloques", "es_regexp",
         "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let tiene = bd.prepare(&format!("PRAGMA table_info({tabla})"))
            .and_then(|mut stmt| stmt
                .query_map([], |f| f.get::<_, String>(1))
                .map(|filas| filas.flatten().any(|c| c == columna)))
            .unwrap_or(false);
        if !tiene {
            let _ = bd.execute(&format!(
                "ALTER TABLE {tabla} ADD COLUMN {columna} {definicion}"),
                []);
        }
    }
}

/// Compila la expresión regular de un bloque con límites de tamaño:
/// un patrón desbocado no debe tumbar el agente.
fn compilar_regexp(texto: &str) -> Result<regex::Regex, String> {
    regex::RegexBuilder::new(texto)
        .size_limit(1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
        .map_err(|e| format!(
            "La expresión regular no es válida: {e}"))
}

struct BloqueLog {
    id: String,
    monitor_id: String,
    nombre: String,
    texto: String,
    es_regexp: bool,
    accion: String,
    contador: i64,
    ultimo_evento: i64,
    ultimo_evento_en: Option<String>,
    coincidencias_ultimo: i64,
}

fn cargar_monitores(bd: &rusqlite::Connection) -> Vec<MonitorLog> {
    asegurar_columnas(bd);
    let mut monitores = Vec::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT id, tipo, ubicacion, servicio_id, nombre_servicio, \
         programacion_tipo, intervalo_seg, ultima_ejecucion \
         FROM logs_monitorizados ORDER BY creado_en, id") {
        if let Ok(filas) = stmt.query_map([], |f| Ok(MonitorLog {
            id: f.get(0)?, tipo: f.get(1)?, ubicacion: f.get(2)?,
            servicio_id: f.get(3)?, nombre_servicio: f.get(4)?,
            programacion_tipo: f.get(5)?, intervalo_seg: f.get(6)?,
            ultima_ejecucion: f.get(7)? })) {
            monitores.extend(filas.flatten());
        }
    }
    monitores
}

fn cargar_bloques(bd: &rusqlite::Connection) -> Vec<BloqueLog> {
    asegurar_columnas(bd);
    let mut bloques = Vec::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT id, monitor_id, nombre, texto, es_regexp, accion, \
         contador, ultimo_evento, ultimo_evento_en, \
         coincidencias_ultimo \
         FROM logs_bloques ORDER BY creado_en, id") {
        if let Ok(filas) = stmt.query_map([], |f| Ok(BloqueLog {
            id: f.get(0)?, monitor_id: f.get(1)?, nombre: f.get(2)?,
            texto: f.get(3)?, es_regexp: f.get::<_, i64>(4)? != 0,
            accion: f.get(5)?, contador: f.get(6)?,
            ultimo_evento: f.get(7)?, ultimo_evento_en: f.get(8)?,
            coincidencias_ultimo: f.get(9)? })) {
            bloques.extend(filas.flatten());
        }
    }
    bloques
}

/// Ubicación efectiva de un monitor: la suya si es un fichero, o la
/// configurada en el servicio/aplicación si es de aplicación (así,
/// si se cambia la ubicación del visor, la vigilancia la sigue).
fn ubicacion_efectiva(bd: &rusqlite::Connection, monitor: &MonitorLog)
    -> Option<String> {
    if monitor.tipo == "aplicacion" {
        let servicio_id = monitor.servicio_id.as_deref()?;
        let config = config_de(bd, servicio_id)?;
        if config.activo && !config.ubicacion.trim().is_empty() {
            Some(config.ubicacion)
        } else { None }
    } else if monitor.ubicacion.trim().is_empty() {
        None
    } else {
        Some(monitor.ubicacion.clone())
    }
}

/// Lista de monitores con sus bloques, para la interfaz (task).
pub fn listar_monitores(bd: &rusqlite::Connection) -> serde_json::Value {
    let bloques = cargar_bloques(bd);
    let monitores: Vec<serde_json::Value> = cargar_monitores(bd).iter()
        .map(|m| {
            let efectiva = ubicacion_efectiva(bd, m);
            serde_json::json!({
                "id": m.id, "tipo": m.tipo,
                "ubicacion": if m.tipo == "aplicacion" {
                    efectiva.clone().unwrap_or_default()
                } else { m.ubicacion.clone() },
                "servicio_id": m.servicio_id,
                "nombre_servicio": m.nombre_servicio,
                "disponible": efectiva.is_some(),
                "programacion": {
                    "tipo": m.programacion_tipo,
                    "segundos": m.intervalo_seg },
                "ultima_ejecucion": m.ultima_ejecucion,
                "bloques": bloques.iter()
                    .filter(|b| b.monitor_id == m.id)
                    .map(|b| serde_json::json!({
                        "id": b.id, "nombre": b.nombre, "texto": b.texto,
                        "es_regexp": b.es_regexp,
                        "accion": b.accion, "contador": b.contador }))
                    .collect::<Vec<_>>(),
            })
        }).collect();
    serde_json::json!({"ok": true, "monitores": monitores,
        "aplicaciones_con_log": aplicaciones_con_log(bd)})
}

/// Servicios y aplicaciones monitorizados con log configurado y
/// activado, con su ruta: para elegirlos al añadir la lectura de
/// logs a la configuración sin reescribir la ubicación.
fn aplicaciones_con_log(bd: &rusqlite::Connection)
    -> Vec<serde_json::Value> {
    let mut lista = Vec::new();
    for tabla in ["servicios_monitorizados",
                  "aplicaciones_monitorizadas"] {
        let sql = format!(
            "SELECT m.id, m.nombre, l.ubicacion, a.alias \
             FROM {tabla} m \
             JOIN logs_local l ON l.servicio_id = m.id \
             LEFT JOIN alias_local a ON a.servicio_id = m.id \
             WHERE l.activo = 1 AND trim(l.ubicacion) <> '' \
             ORDER BY m.nombre");
        if let Ok(mut stmt) = bd.prepare(&sql) {
            if let Ok(filas) = stmt.query_map([], |f| Ok((
                f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                f.get::<_, String>(2)?,
                f.get::<_, Option<String>>(3)?))) {
                for (id, nombre, ubicacion, alias)
                    in filas.flatten() {
                    if lista.iter().any(|v: &serde_json::Value|
                        v["id"] == id) { continue; }
                    lista.push(serde_json::json!({
                        "id": id,
                        "nombre": alias.filter(|a| !a.trim().is_empty())
                            .unwrap_or(nombre),
                        "ubicacion": ubicacion }));
                }
            }
        }
    }
    lista
}

/// Siembra las posiciones al final de los ficheros que ya siguen la
/// estructura: lo ya escrito no cuenta, solo lo nuevo.
fn sembrar_posiciones(bd: &rusqlite::Connection, monitor_id: &str,
                      ubicacion: &str) {
    let _ = bd.execute("DELETE FROM logs_posiciones WHERE monitor_id=?1",
        rusqlite::params![monitor_id]);
    if let Ok(ficheros) = listar_ficheros(ubicacion) {
        for fichero in ficheros {
            let _ = bd.execute(
                "INSERT OR REPLACE INTO logs_posiciones \
                 (monitor_id, ruta, identidad, desplazamiento) VALUES (?1,?2,?3,?4)",
                rusqlite::params![monitor_id, fichero.ruta,
                    identidad_fichero(Path::new(&fichero.ruta)),
                    fichero.tamano as i64]);
        }
    }
}

fn es_ruta_absoluta(ubicacion: &str) -> bool {
    let u = ubicacion.trim();
    u.starts_with('/') || u.starts_with("~/") || u.starts_with("~\\")
        || (u.len() >= 3 && u.as_bytes()[1] == b':'
            && (u.as_bytes()[2] == b'\\' || u.as_bytes()[2] == b'/'))
}

/// Crea o actualiza un monitor (fichero o logs de una aplicación).
/// Al cambiar la fuente se resiembran las posiciones al final.
pub fn guardar_monitor(bd: &rusqlite::Connection,
                       comando: &serde_json::Value) -> serde_json::Value {
    let id = texto_campo(comando, "id", 128);
    // «tipo_monitor», no «tipo»: ese es el tipo de task del comando.
    let tipo = texto_campo(comando, "tipo_monitor", 32);
    if tipo != "fichero" && tipo != "aplicacion" {
        return error_json("Elige si monitorizas un fichero o los logs de una aplicación.");
    }
    let ubicacion = texto_campo(comando, "ubicacion", 1024);
    let servicio_id = texto_campo(comando, "servicio_id", 128);
    let nombre_servicio = texto_campo(comando, "nombre_servicio", 120);
    if ubicacion.chars().any(|c| c.is_control())
        || nombre_servicio.chars().any(|c| c.is_control()) {
        return error_json("La ubicación no es válida.");
    }
    let (ubicacion_guardar, servicio_guardar) = if tipo == "fichero" {
        if ubicacion.is_empty() || !es_ruta_absoluta(&ubicacion) {
            return error_json("Pon la ruta absoluta del fichero de log.");
        }
        (ubicacion.clone(), None)
    } else {
        if servicio_id.is_empty() {
            return error_json("Elige la aplicación o servicio cuyo log quieres monitorizar.");
        }
        match config_de(bd, &servicio_id) {
            Some(c) if c.activo && !c.ubicacion.trim().is_empty() => {}
            _ => return error_json(
                "Esa aplicación no tiene un log configurado y activado."),
        }
        (String::new(), Some(servicio_id.clone()))
    };
    let existente = if id.is_empty() { None } else {
        cargar_monitores(bd).into_iter().find(|m| m.id == id)
    };
    if !id.is_empty() && existente.is_none() {
        return error_json("Ese monitor de logs ya no existe en el agente.");
    }
    if existente.is_none() {
        let total: i64 = bd.query_row(
            "SELECT count(*) FROM logs_monitorizados", [],
            |f| f.get(0)).unwrap_or(0);
        if total >= MAX_MONITORES {
            return error_json("Has llegado al máximo de logs monitorizados en este servidor.");
        }
    }
    // Cadencia: {programacion: {tipo, segundos}}; sin ella se
    // mantiene la guardada (o ciclo al crear), para que los
    // clientes antiguos no la pisen al editar la ruta.
    let (prog_tipo, prog_segundos) =
        match comando.get("programacion") {
            Some(p) => {
                let tipo = p.get("tipo").and_then(|v| v.as_str())
                    .unwrap_or("ciclo");
                if tipo != "ciclo" && tipo != "intervalo"
                    && tipo != "manual" {
                    return error_json(
                        "Elige si se lee en cada ciclo, cada cierto tiempo o de manera manual.");
                }
                let segundos = p.get("segundos")
                    .and_then(|v| v.as_i64()).unwrap_or(300)
                    .clamp(10, 2592000);
                (tipo.to_string(), segundos)
            }
            None => existente.as_ref().map(|m|
                (m.programacion_tipo.clone(), m.intervalo_seg))
                .unwrap_or_else(|| ("ciclo".to_string(), 300)),
        };
    let cadencia_cambia = existente.as_ref().map(|m|
        m.programacion_tipo != prog_tipo
            || m.intervalo_seg != prog_segundos).unwrap_or(true);
    let monitor_id = if id.is_empty() { generar_id() } else { id };
    let fuente_cambia = existente.as_ref().map(|m|
        m.tipo != tipo || m.ubicacion != ubicacion_guardar
            || m.servicio_id != servicio_guardar).unwrap_or(true);
    asegurar_columnas(bd);
    let resultado = bd.execute(
        "INSERT INTO logs_monitorizados \
         (id, tipo, ubicacion, servicio_id, nombre_servicio, \
          programacion_tipo, intervalo_seg, ultima_ejecucion, \
          creado_en) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) \
         ON CONFLICT(id) DO UPDATE SET tipo=excluded.tipo, \
           ubicacion=excluded.ubicacion, servicio_id=excluded.servicio_id, \
           nombre_servicio=excluded.nombre_servicio, \
           programacion_tipo=excluded.programacion_tipo, \
           intervalo_seg=excluded.intervalo_seg, \
           ultima_ejecucion=CASE WHEN ?10 THEN excluded.ultima_ejecucion \
                                 ELSE logs_monitorizados.ultima_ejecucion END",
        rusqlite::params![monitor_id, tipo, ubicacion_guardar,
            servicio_guardar, nombre_servicio, prog_tipo,
            prog_segundos,
            // Al crear o cambiar la cadencia, el reloj del intervalo
            // arranca ahora: la primera lectura llega pasado el
            // intervalo (las posiciones ya están sembradas al final).
            if cadencia_cambia { Some(ahora()) } else { None },
            ahora(), cadencia_cambia]);
    if resultado.is_err() {
        return error_json("No se pudo guardar el monitor de logs en el agente.");
    }
    if fuente_cambia {
        let monitor = MonitorLog {
            id: monitor_id.clone(), tipo: tipo.clone(),
            ubicacion: ubicacion_guardar, servicio_id: servicio_guardar,
            nombre_servicio: nombre_servicio.clone(),
            programacion_tipo: prog_tipo.clone(),
            intervalo_seg: prog_segundos, ultima_ejecucion: None };
        if let Some(efectiva) = ubicacion_efectiva(bd, &monitor) {
            sembrar_posiciones(bd, &monitor_id, &efectiva);
        } else {
            let _ = bd.execute(
                "DELETE FROM logs_posiciones WHERE monitor_id=?1",
                rusqlite::params![monitor_id]);
        }
    }
    serde_json::json!({"ok": true, "id": monitor_id})
}

/// Borra un monitor con sus bloques y posiciones.
pub fn borrar_monitor(bd: &rusqlite::Connection,
                      comando: &serde_json::Value) -> serde_json::Value {
    let id = texto_campo(comando, "id", 128);
    if id.is_empty() { return error_json("Falta el monitor a borrar."); }
    let _ = bd.execute("DELETE FROM logs_bloques WHERE monitor_id=?1",
        rusqlite::params![id]);
    let _ = bd.execute("DELETE FROM logs_posiciones WHERE monitor_id=?1",
        rusqlite::params![id]);
    let borrados = bd.execute("DELETE FROM logs_monitorizados WHERE id=?1",
        rusqlite::params![id]).unwrap_or(0);
    serde_json::json!({"ok": true, "existia": borrados > 0})
}

/// Al dejar de monitorizar un servicio/aplicación, su monitor de
/// logs se va con él.
pub fn borrar_monitores_de_servicio(bd: &rusqlite::Connection,
                                    servicio_id: &str) {
    for monitor in cargar_monitores(bd).iter()
        .filter(|m| m.servicio_id.as_deref() == Some(servicio_id)) {
        let _ = bd.execute("DELETE FROM logs_bloques WHERE monitor_id=?1",
            rusqlite::params![monitor.id]);
        let _ = bd.execute("DELETE FROM logs_posiciones WHERE monitor_id=?1",
            rusqlite::params![monitor.id]);
        let _ = bd.execute("DELETE FROM logs_monitorizados WHERE id=?1",
            rusqlite::params![monitor.id]);
    }
}

/// Crea o actualiza un bloque de búsqueda de un monitor.
pub fn guardar_bloque(bd: &rusqlite::Connection,
                      comando: &serde_json::Value) -> serde_json::Value {
    let monitor_id = texto_campo(comando, "monitor_id", 128);
    let id = texto_campo(comando, "id", 128);
    let texto = texto_campo(comando, "texto", 500);
    let es_regexp = comando.get("es_regexp")
        .and_then(|v| v.as_bool()).unwrap_or(false);
    let accion = texto_campo(comando, "accion", 32);
    let mut nombre = texto_campo(comando, "nombre", 80);
    if !cargar_monitores(bd).iter().any(|m| m.id == monitor_id) {
        return error_json("Ese monitor de logs ya no existe en el agente.");
    }
    if texto.is_empty() || texto.chars().any(|c| c.is_control()) {
        return error_json("Pon el texto que se busca en el log.");
    }
    if es_regexp {
        if let Err(e) = compilar_regexp(&texto) {
            return error_json(&e);
        }
    }
    if !matches!(accion.as_str(), "alertar" | "error" | "acumular") {
        return error_json("Elige qué significa que aparezca: alertar, error o acumular.");
    }
    if nombre.chars().any(|c| c.is_control()) {
        return error_json("El nombre del bloque no es válido.");
    }
    if nombre.is_empty() {
        if accion == "acumular" {
            return error_json("Pon un nombre al acumulado: es el que se verá en Estadísticas.");
        }
        nombre = texto.chars().take(80).collect();
    }
    let existente = if id.is_empty() { None } else {
        cargar_bloques(bd).into_iter()
            .find(|b| b.id == id && b.monitor_id == monitor_id)
    };
    if !id.is_empty() && existente.is_none() {
        return error_json("Ese bloque ya no existe en el agente.");
    }
    if existente.is_none() {
        let total: i64 = bd.query_row(
            "SELECT count(*) FROM logs_bloques WHERE monitor_id=?1",
            rusqlite::params![monitor_id], |f| f.get(0)).unwrap_or(0);
        if total >= MAX_BLOQUES_POR_MONITOR {
            return error_json("Has llegado al máximo de bloques en este log.");
        }
    }
    let bloque_id = if id.is_empty() { generar_id() } else { id };
    asegurar_columnas(bd);
    let resultado = bd.execute(
        "INSERT INTO logs_bloques \
         (id, monitor_id, nombre, texto, es_regexp, accion, creado_en) \
         VALUES (?1,?2,?3,?4,?5,?6,?7) \
         ON CONFLICT(id) DO UPDATE SET nombre=excluded.nombre, \
           texto=excluded.texto, es_regexp=excluded.es_regexp, \
           accion=excluded.accion",
        rusqlite::params![bloque_id, monitor_id, nombre, texto,
            if es_regexp { 1 } else { 0 }, accion, ahora()]);
    if resultado.is_err() {
        return error_json("No se pudo guardar el bloque en el agente.");
    }
    serde_json::json!({"ok": true, "id": bloque_id})
}

pub fn borrar_bloque(bd: &rusqlite::Connection,
                     comando: &serde_json::Value) -> serde_json::Value {
    let id = texto_campo(comando, "id", 128);
    if id.is_empty() { return error_json("Falta el bloque a borrar."); }
    let borrados = bd.execute("DELETE FROM logs_bloques WHERE id=?1",
        rusqlite::params![id]).unwrap_or(0);
    serde_json::json!({"ok": true, "existia": borrados > 0})
}

/// Lee las líneas nuevas de un fichero desde la posición guardada y
/// actualiza la posición. Devuelve el texto nuevo completo (solo
/// líneas terminadas; la parcial final se espera al ciclo siguiente,
/// salvo que sea enorme y haya que avanzar para no atascarse).
fn leer_lineas_nuevas(bd: &rusqlite::Connection, monitor_id: &str,
                      fichero: &FicheroLog, presupuesto: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let ruta = Path::new(&fichero.ruta);
    let identidad = identidad_fichero(ruta);
    let guardada: Option<(String, i64)> = bd.query_row(
        "SELECT identidad, desplazamiento FROM logs_posiciones \
         WHERE monitor_id=?1 AND ruta=?2",
        rusqlite::params![monitor_id, fichero.ruta],
        |f| Ok((f.get(0)?, f.get(1)?))).ok();
    // Sin posición: fichero nuevo tras la siembra inicial (p. ej. el
    // rotado que acaba de aparecer): se lee desde el principio.
    // Identidad distinta o truncado: también desde el principio.
    let mut desde: u64 = match &guardada {
        Some((id_guardada, desplazamiento))
            if (id_guardada.is_empty() || identidad.is_empty()
                || *id_guardada == identidad)
                && *desplazamiento >= 0
                && (*desplazamiento as u64) <= fichero.tamano =>
            *desplazamiento as u64,
        _ => 0,
    };
    if desde >= fichero.tamano {
        guardar_posicion(bd, monitor_id, fichero, &identidad,
                         fichero.tamano);
        return String::new();
    }
    let Ok(mut archivo) = std::fs::File::open(ruta) else {
        return String::new();
    };
    if archivo.seek(SeekFrom::Start(desde)).is_err() {
        return String::new();
    }
    let a_leer = (fichero.tamano - desde)
        .min(TOPE_LECTURA_CICLO).min(presupuesto);
    if a_leer == 0 { return String::new(); }
    let mut bufer = vec![0u8; a_leer as usize];
    let leidos = archivo.read(&mut bufer).unwrap_or(0);
    bufer.truncate(leidos);
    // Solo líneas completas: si el trozo no acaba en salto y no se
    // llegó al final del fichero, la última parcial se deja para el
    // siguiente ciclo (puede estar escribiéndose).
    let mut utiles = bufer.len();
    if desde + (leidos as u64) < fichero.tamano
        || !bufer.ends_with(b"\n") {
        if let Some(pos) = bufer.iter().rposition(|b| *b == b'\n') {
            utiles = pos + 1;
        } else if bufer.len() < 1024 * 1024
            && desde + (leidos as u64) >= fichero.tamano {
            // Última línea sin salto al final del fichero: puede
            // seguir creciendo; se espera a que tenga salto o crezca.
            utiles = 0;
        }
    }
    desde += utiles as u64;
    guardar_posicion(bd, monitor_id, fichero, &identidad, desde);
    String::from_utf8_lossy(&bufer[..utiles]).into_owned()
}

fn guardar_posicion(bd: &rusqlite::Connection, monitor_id: &str,
                    fichero: &FicheroLog, identidad: &str,
                    desplazamiento: u64) {
    let _ = bd.execute(
        "INSERT OR REPLACE INTO logs_posiciones \
         (monitor_id, ruta, identidad, desplazamiento) VALUES (?1,?2,?3,?4)",
        rusqlite::params![monitor_id, fichero.ruta, identidad,
            desplazamiento as i64]);
}

/// Escanea todos los monitores: lee solo líneas nuevas, suma los
/// acumulados y registra el evento de los bloques de alerta/error.
/// Se llama en cada ciclo de métricas, haya conexión o no: los
/// contadores y el último evento quedan en el SQLite y viajan en el
/// siguiente ciclo que conecte.
pub fn escanear(bd: &rusqlite::Connection) {
    let monitores = cargar_monitores(bd);
    if monitores.is_empty() { return; }
    let bloques = cargar_bloques(bd);
    for monitor in &monitores {
        // Cadencia: manual solo se lee a petición («Leer ahora»);
        // intervalo, cada cierto tiempo comprobado contra la
        // última lectura (las líneas se acumulan entre lecturas;
        // las posiciones no avanzan hasta leer); ciclo, siempre.
        if monitor.programacion_tipo == "manual" { continue; }
        if monitor.programacion_tipo == "intervalo" {
            let toca = monitor.ultima_ejecucion.as_deref()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(|ultima| (chrono::Utc::now()
                    - ultima.with_timezone(&chrono::Utc))
                    .num_seconds() >= monitor.intervalo_seg)
                .unwrap_or(true);
            if !toca { continue; }
        }
        escanear_uno(bd, monitor, &bloques);
    }
}

/// Lectura a petición de un monitor (cadencia manual, o «Leer
/// ahora» en cualquier cadencia): lee las líneas nuevas acumuladas
/// desde la última lectura y aplica sus bloques.
pub fn escanear_manual(bd: &rusqlite::Connection,
                       comando: &serde_json::Value)
    -> serde_json::Value {
    let id = texto_campo(comando, "id", 128);
    let monitores = cargar_monitores(bd);
    let Some(monitor) = monitores.iter().find(|m| m.id == id) else {
        return error_json("Ese monitor de logs ya no existe en el agente.");
    };
    let bloques = cargar_bloques(bd);
    escanear_uno(bd, monitor, &bloques);
    serde_json::json!({"ok": true})
}

fn escanear_uno(bd: &rusqlite::Connection, monitor: &MonitorLog,
                bloques: &[BloqueLog]) {
    {
        let bloques_monitor: Vec<&BloqueLog> = bloques.iter()
            .filter(|b| b.monitor_id == monitor.id).collect();
        if bloques_monitor.is_empty() { return; }
        let _ = bd.execute(
            "UPDATE logs_monitorizados SET ultima_ejecucion=?2 \
             WHERE id=?1",
            rusqlite::params![monitor.id, ahora()]);
        let Some(ubicacion) = ubicacion_efectiva(bd, monitor) else {
            return;
        };
        let Ok(ficheros) = listar_ficheros(&ubicacion) else { return };
        // Fuera comprimidos del escaneo (rotados .gz y similares):
        // como texto no casan ningún bloque.
        let ficheros: Vec<FicheroLog> = ficheros.into_iter()
            .filter(|f| !es_comprimido(&f.ruta)).collect();
        // Posiciones de ficheros que ya no siguen la estructura
        // (rotados fuera del patrón): fuera, para no acumular filas.
        if let Ok(mut stmt) = bd.prepare(
            "SELECT ruta FROM logs_posiciones WHERE monitor_id=?1") {
            if let Ok(rutas) = stmt.query_map(
                rusqlite::params![monitor.id],
                |f| f.get::<_, String>(0)) {
                for ruta in rutas.flatten() {
                    if !ficheros.iter().any(|f| f.ruta == ruta) {
                        let _ = bd.execute(
                            "DELETE FROM logs_posiciones \
                             WHERE monitor_id=?1 AND ruta=?2",
                            rusqlite::params![monitor.id, ruta]);
                    }
                }
            }
        }
        let mut texto_nuevo = String::new();
        let mut presupuesto = TOPE_LECTURA_MONITOR;
        for fichero in &ficheros {
            if presupuesto == 0 { break; }
            let leido = leer_lineas_nuevas(bd, &monitor.id, fichero,
                                           presupuesto);
            presupuesto = presupuesto.saturating_sub(leido.len() as u64);
            texto_nuevo.push_str(&leido);
        }
        if texto_nuevo.is_empty() { return; }
        for bloque in bloques_monitor {
            let regexp = if bloque.es_regexp {
                compilar_regexp(&bloque.texto).ok()
            } else { None };
            if bloque.es_regexp && regexp.is_none() { continue; }
            let coincidencias = texto_nuevo.lines()
                .filter(|linea| match &regexp {
                    Some(re) => re.is_match(linea),
                    None => linea.contains(&bloque.texto),
                }).count() as i64;
            if coincidencias == 0 { continue; }
            match bloque.accion.as_str() {
                "acumular" => {
                    let _ = bd.execute(
                        "UPDATE logs_bloques SET contador=contador+?2 \
                         WHERE id=?1",
                        rusqlite::params![bloque.id, coincidencias]);
                }
                _ => {
                    let _ = bd.execute(
                        "UPDATE logs_bloques SET \
                           ultimo_evento=ultimo_evento+1, \
                           ultimo_evento_en=?2, coincidencias_ultimo=?3 \
                         WHERE id=?1",
                        rusqlite::params![bloque.id, ahora(),
                            coincidencias]);
                }
            }
        }
    }
}

/// Lo que viaja al centro en cada ciclo: el último evento de cada
/// bloque de alerta/error que ya ha saltado (el centro deduplica por
/// número de evento y reabre la alerta solo si es uno nuevo), la
/// lista de bloques de alerta existentes (para que el centro borre
/// las alertas de bloques eliminados) y los acumulados con su
/// contador. Ninguna línea de log sale del servidor.
pub fn estado_para_centro(bd: &rusqlite::Connection)
    -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    let monitores = cargar_monitores(bd);
    let bloques = cargar_bloques(bd);
    let mut eventos = Vec::new();
    let mut ids_alerta = Vec::new();
    let mut acumulados = Vec::new();
    for bloque in &bloques {
        match bloque.accion.as_str() {
            "acumular" => acumulados.push(serde_json::json!({
                "bloque_id": bloque.id, "nombre": bloque.nombre,
                "contador": bloque.contador })),
            "alertar" | "error" => {
                ids_alerta.push(serde_json::json!(bloque.id));
                if bloque.ultimo_evento > 0 {
                    let monitor = monitores.iter()
                        .find(|m| m.id == bloque.monitor_id);
                    eventos.push(serde_json::json!({
                        "bloque_id": bloque.id,
                        "monitor_id": bloque.monitor_id,
                        "nombre": bloque.nombre,
                        "texto": bloque.texto,
                        "nivel": if bloque.accion == "error" {
                            "error" } else { "alerta" },
                        "servicio_id": monitor
                            .and_then(|m| m.servicio_id.clone()),
                        "nombre_servicio": monitor
                            .map(|m| m.nombre_servicio.clone())
                            .unwrap_or_default(),
                        "ubicacion": monitor
                            .and_then(|m| ubicacion_efectiva(bd, m))
                            .unwrap_or_default(),
                        "evento": bloque.ultimo_evento,
                        "coincidencias": bloque.coincidencias_ultimo,
                        "en": bloque.ultimo_evento_en,
                    }));
                }
            }
            _ => {}
        }
    }
    (serde_json::Value::Array(eventos),
     serde_json::Value::Array(ids_alerta),
     serde_json::Value::Array(acumulados))
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn el_asterisco_no_cruza_carpetas() {
        assert!(ruta_coincide("/var/log/app-*.log", "/var/log/app-2026-12-20.log"));
        assert!(!ruta_coincide("/var/log/app-*.log", "/var/log/sub/app-1.log"));
        assert!(ruta_coincide("/var/log/tomcat*/catalina.out",
                              "/var/log/tomcat10/catalina.out"));
        assert!(ruta_coincide(r"C:\inetpub\logs\LogFiles\W3SVC*\*.log",
                              r"C:\inetpub\logs\LogFiles\W3SVC1\u_ex261220.log"));
        assert!(!ruta_coincide("/var/log/nginx/error.log",
                               "/etc/passwd"));
    }

    #[test]
    fn lista_rotados_del_mas_reciente_al_mas_antiguo() {
        let carpeta = std::env::temp_dir()
            .join(format!("farant-prueba-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&carpeta);
        std::fs::create_dir_all(carpeta.join("sub")).unwrap();
        std::fs::write(carpeta.join("app-2026-12-19.log"), "viejo").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(carpeta.join("app-2026-12-20.log"), "nuevo").unwrap();
        std::fs::write(carpeta.join("otro.txt"), "no").unwrap();
        std::fs::write(carpeta.join("sub/app-2026-12-21.log"), "no").unwrap();
        let patron = format!("{}/app-*.log", carpeta.display());
        let ficheros = listar_ficheros(&patron).unwrap();
        assert_eq!(ficheros.len(), 2);
        assert_eq!(ficheros[0].nombre, "app-2026-12-20.log");
        assert_eq!(ficheros[1].nombre, "app-2026-12-19.log");
        // Sin elección se resuelve el más reciente; un fichero de
        // fuera de la estructura se rechaza.
        assert_eq!(resolver_fichero(&patron, None).unwrap().nombre,
                   "app-2026-12-20.log");
        assert!(resolver_fichero(&patron, Some("/etc/passwd")).is_err());
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn comprobar_dice_si_existe_y_cuantos_con_asterisco() {
        let carpeta = std::env::temp_dir()
            .join(format!("farant-prueba-comprobar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&carpeta);
        std::fs::create_dir_all(&carpeta).unwrap();
        std::fs::write(carpeta.join("app-1.log"), "a").unwrap();
        std::fs::write(carpeta.join("app-2.log"), "b").unwrap();
        let uno = comprobar(&format!("{}/app-1.log", carpeta.display()));
        assert_eq!(uno["existe"], true);
        assert_eq!(uno["cantidad"], 1);
        assert_eq!(uno["patron"], false);
        let varios = comprobar(&format!("{}/app-*.log", carpeta.display()));
        assert_eq!(varios["existe"], true);
        assert_eq!(varios["cantidad"], 2);
        assert_eq!(varios["patron"], true);
        let ninguno = comprobar(&format!("{}/no-*.log", carpeta.display()));
        assert_eq!(ninguno["existe"], false);
        assert_eq!(ninguno["cantidad"], 0);
        assert_eq!(comprobar("")["existe"], false);
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn la_configuracion_persiste_y_se_borra_al_desactivar_sin_ubicacion() {
        let bd = rusqlite::Connection::open_in_memory().unwrap();
        bd.execute_batch(
            "CREATE TABLE logs_local (servicio_id TEXT PRIMARY KEY, \
             ubicacion TEXT NOT NULL DEFAULT '', activo INTEGER NOT NULL DEFAULT 0, inicios_sesion INTEGER NOT NULL DEFAULT 0)")
            .unwrap();
        guardar_config(&bd, "s1", &LogConfig {
            ubicacion: "/var/log/app-*.log".into(), activo: true, inicios_sesion: true });
        let config = config_de(&bd, "s1").unwrap();
        assert_eq!(config.ubicacion, "/var/log/app-*.log");
        assert!(config.activo);
        assert_eq!(cargar_logs(&bd)["s1"]["activo"], true);
        assert_eq!(cargar_logs(&bd)["s1"]["inicios_sesion"], true);
        assert!(config.inicios_sesion);
        guardar_config(&bd, "s1", &LogConfig {
            ubicacion: String::new(), activo: false, inicios_sesion: false });
        assert!(config_de(&bd, "s1").is_none());
    }

    fn bd_monitorizacion() -> rusqlite::Connection {
        let bd = rusqlite::Connection::open_in_memory().unwrap();
        bd.execute_batch(
            "CREATE TABLE logs_local (servicio_id TEXT PRIMARY KEY, \
             ubicacion TEXT NOT NULL DEFAULT '', activo INTEGER NOT NULL DEFAULT 0, inicios_sesion INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE logs_monitorizados (id TEXT PRIMARY KEY, \
             tipo TEXT NOT NULL DEFAULT 'fichero', ubicacion TEXT NOT NULL DEFAULT '', \
             servicio_id TEXT, nombre_servicio TEXT NOT NULL DEFAULT '', \
             creado_en TEXT NOT NULL DEFAULT '');
             CREATE TABLE logs_bloques (id TEXT PRIMARY KEY, monitor_id TEXT NOT NULL, \
             nombre TEXT NOT NULL DEFAULT '', texto TEXT NOT NULL DEFAULT '', \
             accion TEXT NOT NULL DEFAULT 'alertar', contador INTEGER NOT NULL DEFAULT 0, \
             ultimo_evento INTEGER NOT NULL DEFAULT 0, ultimo_evento_en TEXT, \
             coincidencias_ultimo INTEGER NOT NULL DEFAULT 0, \
             creado_en TEXT NOT NULL DEFAULT '');
             CREATE TABLE logs_posiciones (monitor_id TEXT NOT NULL, ruta TEXT NOT NULL, \
             identidad TEXT NOT NULL DEFAULT '', desplazamiento INTEGER NOT NULL DEFAULT 0, \
             PRIMARY KEY (monitor_id, ruta))")
            .unwrap();
        bd
    }

    fn carpeta_prueba(nombre: &str) -> PathBuf {
        let carpeta = std::env::temp_dir()
            .join(format!("farant-prueba-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&carpeta);
        std::fs::create_dir_all(&carpeta).unwrap();
        carpeta
    }

    fn anadir_lineas(ruta: &Path, texto: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true)
            .open(ruta).unwrap();
        f.write_all(texto.as_bytes()).unwrap();
    }

    #[test]
    fn monitoriza_solo_lineas_nuevas_y_acumula() {
        let carpeta = carpeta_prueba("monitorizar");
        let ruta = carpeta.join("app.log");
        // Histórico previo: no debe contar al crear el monitor.
        std::fs::write(&ruta, "ERROR viejo\nlogin ok\nERROR viejo 2\n").unwrap();
        let bd = bd_monitorizacion();
        let monitor = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "fichero", "ubicacion": ruta.to_string_lossy() }));
        assert_eq!(monitor["ok"], true, "{monitor}");
        let monitor_id = monitor["id"].as_str().unwrap().to_string();
        for (nombre, texto, accion) in [
            ("Errores", "ERROR", "error"),
            ("Avisos", "WARN", "alertar"),
            ("Logins", "login ok", "acumular"),
        ] {
            let bloque = guardar_bloque(&bd, &serde_json::json!({
                "monitor_id": monitor_id, "nombre": nombre,
                "texto": texto, "accion": accion }));
            assert_eq!(bloque["ok"], true, "{bloque}");
        }
        escanear(&bd);
        let (eventos, ids, acumulados) = estado_para_centro(&bd);
        assert_eq!(eventos.as_array().unwrap().len(), 0);
        assert_eq!(ids.as_array().unwrap().len(), 2);
        assert_eq!(acumulados[0]["contador"], 0);

        anadir_lineas(&ruta, "login ok\nWARN algo\nlogin ok\nERROR nuevo\n");
        escanear(&bd);
        let (eventos, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(eventos.as_array().unwrap().len(), 2);
        let error = eventos.as_array().unwrap().iter()
            .find(|e| e["nivel"] == "error").unwrap();
        assert_eq!(error["evento"], 1);
        assert_eq!(error["coincidencias"], 1);
        assert_eq!(acumulados[0]["nombre"], "Logins");
        assert_eq!(acumulados[0]["contador"], 2);

        // Sin líneas nuevas no hay evento nuevo ni suma.
        escanear(&bd);
        let (eventos, _, acumulados) = estado_para_centro(&bd);
        assert!(eventos.as_array().unwrap().iter()
            .all(|e| e["evento"] == 1));
        assert_eq!(acumulados[0]["contador"], 2);

        // Línea parcial sin salto: se espera a que se complete.
        anadir_lineas(&ruta, "ERROR parcial");
        escanear(&bd);
        let (eventos, _, _) = estado_para_centro(&bd);
        assert!(eventos.as_array().unwrap().iter()
            .find(|e| e["nivel"] == "error").unwrap()["evento"] == 1);
        anadir_lineas(&ruta, " completado\n");
        escanear(&bd);
        let (eventos, _, _) = estado_para_centro(&bd);
        assert!(eventos.as_array().unwrap().iter()
            .find(|e| e["nivel"] == "error").unwrap()["evento"] == 2);
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn rotacion_y_truncado_se_leyen_desde_el_principio() {
        let carpeta = carpeta_prueba("rotacion");
        let ruta = carpeta.join("app.log");
        std::fs::write(&ruta, "arranque\n").unwrap();
        let bd = bd_monitorizacion();
        let monitor = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "fichero", "ubicacion": ruta.to_string_lossy() }));
        let monitor_id = monitor["id"].as_str().unwrap().to_string();
        guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "nombre": "Errores",
            "texto": "ERROR", "accion": "acumular" }));
        // Rotación: el fichero pasa a app.log.1 y nace uno nuevo
        // con líneas ya escritas antes del siguiente ciclo.
        std::fs::rename(&ruta, carpeta.join("app.log.1")).unwrap();
        std::fs::write(&ruta, "ERROR tras rotar\nERROR otro\n").unwrap();
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 2);
        // Truncado (copytruncate): tamaño menor que el desplazamiento.
        std::fs::write(&ruta, "ERROR truncado\n").unwrap();
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 3);
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn patron_asterisco_revisa_todos_los_ficheros() {
        let carpeta = carpeta_prueba("patron");
        std::fs::write(carpeta.join("app-2026-12-19.log"), "ERROR viejo\n").unwrap();
        std::fs::write(carpeta.join("app-2026-12-20.log"), "arranque\n").unwrap();
        let bd = bd_monitorizacion();
        let patron = format!("{}/app-*.log", carpeta.display());
        let monitor = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "fichero", "ubicacion": patron }));
        let monitor_id = monitor["id"].as_str().unwrap().to_string();
        guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "nombre": "Errores",
            "texto": "ERROR", "accion": "acumular" }));
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 0);
        // Línea nueva en el rotado antiguo y fichero nuevo del patrón.
        anadir_lineas(&carpeta.join("app-2026-12-19.log"), "ERROR tardio\n");
        std::fs::write(carpeta.join("app-2026-12-21.log"), "ERROR nuevo\n").unwrap();
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 2);
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn monitor_de_aplicacion_sigue_la_ubicacion_configurada() {
        let carpeta = carpeta_prueba("aplicacion");
        let ruta = carpeta.join("servicio.log");
        std::fs::write(&ruta, "arranque\n").unwrap();
        let bd = bd_monitorizacion();
        // Sin log configurado no se puede crear.
        let sin_log = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "aplicacion", "servicio_id": "s1",
            "nombre_servicio": "Mi app" }));
        assert_eq!(sin_log["ok"], false);
        guardar_config(&bd, "s1", &LogConfig {
            ubicacion: ruta.to_string_lossy().to_string(), activo: true, inicios_sesion: false });
        let monitor = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "aplicacion", "servicio_id": "s1",
            "nombre_servicio": "Mi app" }));
        assert_eq!(monitor["ok"], true, "{monitor}");
        let monitor_id = monitor["id"].as_str().unwrap().to_string();
        guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "nombre": "Fallos",
            "texto": "FATAL", "accion": "error" }));
        anadir_lineas(&ruta, "FATAL caida\n");
        escanear(&bd);
        let (eventos, _, _) = estado_para_centro(&bd);
        assert_eq!(eventos[0]["servicio_id"], "s1");
        assert_eq!(eventos[0]["nombre_servicio"], "Mi app");
        assert_eq!(eventos[0]["nivel"], "error");
        // Al borrar el servicio, su monitor se va con él.
        borrar_monitores_de_servicio(&bd, "s1");
        assert_eq!(listar_monitores(&bd)["monitores"]
            .as_array().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn validaciones_de_monitor_y_bloque() {
        let bd = bd_monitorizacion();
        assert_eq!(guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "fichero", "ubicacion": "relativo/app.log" }))["ok"], false);
        let monitor = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "fichero", "ubicacion": "/var/log/app-*.log" }));
        assert_eq!(monitor["ok"], true);
        let monitor_id = monitor["id"].as_str().unwrap().to_string();
        // Acumular exige nombre; alertar lo toma del texto.
        assert_eq!(guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "texto": "login",
            "accion": "acumular" }))["ok"], false);
        let bloque = guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "texto": "ERROR",
            "accion": "alertar" }));
        assert_eq!(bloque["ok"], true);
        let lista = listar_monitores(&bd);
        assert_eq!(lista["monitores"][0]["bloques"][0]["nombre"], "ERROR");
        // Editar y borrar el bloque.
        let bloque_id = bloque["id"].as_str().unwrap().to_string();
        assert_eq!(guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "id": bloque_id,
            "nombre": "Errores graves", "texto": "FATAL",
            "accion": "error" }))["ok"], true);
        let lista = listar_monitores(&bd);
        assert_eq!(lista["monitores"][0]["bloques"][0]["accion"], "error");
        assert_eq!(borrar_bloque(&bd, &serde_json::json!({
            "id": bloque_id }))["existia"], true);
        assert_eq!(borrar_monitor(&bd, &serde_json::json!({
            "id": monitor_id }))["existia"], true);
    }

    #[test]
    fn bloque_regexp_y_cadencia_intervalo() {
        let carpeta = carpeta_prueba("regexp-cadencia");
        let ruta = carpeta.join("app.log");
        std::fs::write(&ruta, "arranque\n").unwrap();
        let bd = bd_monitorizacion();
        // Regexp inválida: rechazada al guardar.
        let monitor = guardar_monitor(&bd, &serde_json::json!({
            "tipo_monitor": "fichero",
            "ubicacion": ruta.to_string_lossy(),
            "programacion": {"tipo": "intervalo", "segundos": 300} }));
        assert_eq!(monitor["ok"], true, "{monitor}");
        let monitor_id = monitor["id"].as_str().unwrap().to_string();
        assert_eq!(guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "nombre": "Mal",
            "texto": "ERROR(", "es_regexp": true,
            "accion": "acumular" }))["ok"], false);
        let bloque = guardar_bloque(&bd, &serde_json::json!({
            "monitor_id": monitor_id, "nombre": "Errores 5xx",
            "texto": r"HTTP 5\d\d", "es_regexp": true,
            "accion": "acumular" }));
        assert_eq!(bloque["ok"], true, "{bloque}");
        let lista = listar_monitores(&bd);
        assert_eq!(lista["monitores"][0]["programacion"]["tipo"],
                   "intervalo");
        assert_eq!(lista["monitores"][0]["bloques"][0]["es_regexp"],
                   true);
        // Con intervalo recién creado aún no toca leer.
        anadir_lineas(&ruta, "HTTP 503 caido\nHTTP 200 ok\n");
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 0);
        // Pasado el intervalo (última lectura atrasada) sí lee, y
        // solo cuenta la línea que casa con la regexp.
        bd.execute("UPDATE logs_monitorizados SET \
            ultima_ejecucion='2020-01-01T00:00:00+00:00' WHERE id=?1",
            rusqlite::params![monitor_id]).unwrap();
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 1);
        // Manual: el ciclo no lee; «Leer ahora» sí.
        let manual = guardar_monitor(&bd, &serde_json::json!({
            "id": monitor_id, "tipo_monitor": "fichero",
            "ubicacion": ruta.to_string_lossy(),
            "programacion": {"tipo": "manual", "segundos": 300} }));
        assert_eq!(manual["ok"], true, "{manual}");
        anadir_lineas(&ruta, "HTTP 502 otro\n");
        escanear(&bd);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 1);
        let leido = escanear_manual(&bd, &serde_json::json!({
            "id": monitor_id }));
        assert_eq!(leido["ok"], true);
        let (_, _, acumulados) = estado_para_centro(&bd);
        assert_eq!(acumulados[0]["contador"], 2);
        let _ = std::fs::remove_dir_all(&carpeta);
    }
}
