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
}

/// Todas las configuraciones de log guardadas, por id de
/// servicio/aplicación: {id: {ubicacion, activo}}.
pub fn cargar_logs(bd: &rusqlite::Connection) -> serde_json::Value {
    let mut mapa = serde_json::Map::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT servicio_id, ubicacion, activo FROM logs_local") {
        if let Ok(filas) = stmt.query_map([], |f| Ok((
            f.get::<_, String>(0)?, f.get::<_, String>(1)?,
            f.get::<_, i64>(2)?))) {
            for fila in filas.flatten() {
                mapa.insert(fila.0, serde_json::json!({
                    "ubicacion": fila.1, "activo": fila.2 != 0 }));
            }
        }
    }
    serde_json::Value::Object(mapa)
}

pub fn config_de(bd: &rusqlite::Connection, servicio_id: &str)
    -> Option<LogConfig> {
    bd.query_row(
        "SELECT ubicacion, activo FROM logs_local WHERE servicio_id=?1",
        rusqlite::params![servicio_id],
        |f| Ok(LogConfig { ubicacion: f.get(0)?,
                           activo: f.get::<_, i64>(1)? != 0 })).ok()
}

/// Guarda la configuración; sin ubicación y desactivada, se borra la
/// fila (no queda nada que recordar).
pub fn guardar_config(bd: &rusqlite::Connection, servicio_id: &str,
                      config: &LogConfig) {
    let ubicacion = config.ubicacion.trim();
    if ubicacion.is_empty() && !config.activo {
        borrar_config(bd, servicio_id);
        return;
    }
    let _ = bd.execute(
        "INSERT OR REPLACE INTO logs_local (servicio_id, ubicacion, activo) \
         VALUES (?1,?2,?3)",
        rusqlite::params![servicio_id, ubicacion,
                          if config.activo { 1 } else { 0 }]);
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
             ubicacion TEXT NOT NULL DEFAULT '', activo INTEGER NOT NULL DEFAULT 0)")
            .unwrap();
        guardar_config(&bd, "s1", &LogConfig {
            ubicacion: "/var/log/app-*.log".into(), activo: true });
        let config = config_de(&bd, "s1").unwrap();
        assert_eq!(config.ubicacion, "/var/log/app-*.log");
        assert!(config.activo);
        assert_eq!(cargar_logs(&bd)["s1"]["activo"], true);
        guardar_config(&bd, "s1", &LogConfig {
            ubicacion: String::new(), activo: false });
        assert!(config_de(&bd, "s1").is_none());
    }
}
