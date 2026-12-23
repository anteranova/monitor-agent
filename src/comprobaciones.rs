// Comprobaciones periódicas y queries SELECT programadas.
//
// Viven SOLO en el SQLite de este agente: la configuración de la
// herramienta (destino, cabeceras, cuerpo…) en
// herramientas_programadas y la query en consultas_bd_programadas
// (las credenciales, en recursos_bd). El centro nunca guarda nada
// de ese contenido: en cada ciclo solo recibe el estado resumido
// (nombre, tipo, ok/no ok, resumen sin destino, latencia, en
// HTTPS días de certificado y la salida de la última ejecución
// automática; en una query, su resultado acotado para
// Estadísticas, como la salida de un script programado). La
// última salida queda guardada en ultimo_resultado y se reenvía
// en cada ciclo aunque la cadencia sea larga.
//
// Cadencia como los scripts programados: en cada ciclo (10 s) o
// cada X segundos. El bucle principal llama a revisar_programadas
// en cada ciclo; lo debido corre en su propia tarea, sin tasks del
// centro y sin bloquear la monitorización. Si una comprobación
// sigue en marcha cuando toca otra vez, esa se salta (sin cola).
// Al guardar se programa para ya: corre en el siguiente ciclo.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::{bd, herramientas};

/// Ruta del SQLite local, para abrir conexiones propias desde las
/// tareas de ejecución (la del bucle principal no se comparte).
fn ruta_bd() -> &'static Mutex<Option<PathBuf>> {
    static RUTA: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    RUTA.get_or_init(|| Mutex::new(None))
}

pub fn fijar_ruta_bd(ruta: PathBuf) {
    *ruta_bd().lock().unwrap() = Some(ruta);
}

fn abrir() -> Option<rusqlite::Connection> {
    let ruta = ruta_bd().lock().unwrap().clone()?;
    let conexion = rusqlite::Connection::open(ruta).ok()?;
    let _ = conexion.busy_timeout(std::time::Duration::from_secs(5));
    crear_tablas(&conexion);
    Some(conexion)
}

/// Comprobaciones en marcha ahora mismo (id), para no solapar una
/// consigo misma.
fn en_curso() -> &'static Mutex<HashSet<String>> {
    static MAPA: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MAPA.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn crear_tablas(bd: &rusqlite::Connection) {
    let _ = bd.execute_batch(
        "CREATE TABLE IF NOT EXISTS herramientas_programadas (
            id TEXT PRIMARY KEY,
            nombre TEXT NOT NULL,
            config TEXT NOT NULL,
            intervalo_seg INTEGER NOT NULL DEFAULT 300,
            activa INTEGER NOT NULL DEFAULT 1,
            ultimo_resultado TEXT,
            ultima_ejecucion TEXT,
            creado_en TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS consultas_bd_programadas (
            id TEXT PRIMARY KEY,
            nombre TEXT NOT NULL,
            recurso_id TEXT NOT NULL,
            query TEXT NOT NULL,
            programacion_tipo TEXT NOT NULL DEFAULT 'intervalo',
            intervalo_seg INTEGER NOT NULL DEFAULT 300,
            activa INTEGER NOT NULL DEFAULT 1,
            ultimo_resultado TEXT,
            ultima_ejecucion TEXT,
            proxima_ejecucion TEXT,
            creado_en TEXT NOT NULL
        );");
    // Columnas de cadencia en bases creadas antes de activar el
    // ciclo periódico (la tabla de herramientas ya existía).
    for columna in ["programacion_tipo TEXT NOT NULL DEFAULT 'intervalo'",
                    "proxima_ejecucion TEXT"] {
        let nombre = columna.split_whitespace().next().unwrap_or("");
        let existe = bd.prepare("PRAGMA table_info(herramientas_programadas)")
            .and_then(|mut stmt| stmt.query_map([], |f| f.get::<_, String>(1))
                .map(|filas| filas.flatten().any(|c| c == nombre)))
            .unwrap_or(false);
        if !existe {
            let _ = bd.execute(
                &format!("ALTER TABLE herramientas_programadas ADD COLUMN {columna}"),
                []);
        }
    }
}

fn texto(comando: &Value, clave: &str) -> String {
    comando.get(clave).and_then(|v| v.as_str())
        .unwrap_or("").trim().to_string()
}

/// Nombre visible válido o error claro.
fn nombre_valido(nombre: &str) -> Result<String, String> {
    let nombre = nombre.trim();
    if nombre.is_empty() || nombre.chars().count() > 120
        || nombre.chars().any(|c| c.is_control()) {
        return Err("pon un nombre de hasta 120 caracteres".into());
    }
    Ok(nombre.to_string())
}

/// Cadencia {tipo: manual|ciclo|intervalo, segundos} saneada,
/// como la de los scripts programados (10 s .. 30 días). «Manual»
/// es guardada pero sin correr sola (pausada).
fn programacion(comando: &Value) -> (String, i64) {
    let p = comando.get("programacion").cloned().unwrap_or_else(|| json!({}));
    let tipo = match p.get("tipo").and_then(|v| v.as_str()) {
        Some("manual") => "manual",
        Some("ciclo") => "ciclo",
        _ => "intervalo",
    };
    let segundos = p.get("segundos").and_then(|v| v.as_i64())
        .unwrap_or(300).clamp(10, 2_592_000);
    (tipo.to_string(), segundos)
}

fn programacion_json(tipo: &str, segundos: i64) -> Value {
    json!({ "tipo": tipo, "segundos": segundos })
}

fn nuevo_id(prefijo: &str) -> String {
    // No solo milisegundos: dos guardados en el mismo ms (o un
    // reloj que retrocede) pisaban el id anterior. Contador del
    // proceso + pid + nanosegundos lo hacen único en la práctica.
    static CONTADOR: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let n = CONTADOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    format!("{prefijo}{nanos:x}-{}-{n}", std::process::id())
}

fn id_valido(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Valida la configuración de una herramienta antes de guardarla:
/// tipo conocido, destino presente y cabeceras de webservice con
/// formato «Nombre: valor» (así un error de cabecera no aparece
/// luego en cada ciclo ni filtra la línea en un mensaje).
fn validar_config(config: &Value) -> Result<(String, String), String> {
    let tipo = texto(config, "tipo");
    if !["ping", "webservice", "https", "telnet", "puertos"].contains(&tipo.as_str()) {
        return Err("tipo de herramienta no válido".into());
    }
    let destino = texto(config, "destino");
    if destino.is_empty() || destino.len() > 2048
        || destino.chars().any(|c| c.is_control()) {
        return Err("escribe el destino de la comprobación".into());
    }
    let opciones = config.get("opciones").cloned().unwrap_or_else(|| json!({}));
    if !opciones.is_object() {
        return Err("las opciones no son válidas".into());
    }
    if tipo == "puertos" {
        herramientas::analizar_puertos(&destino)?;
        let accion = opciones.get("accion")
            .and_then(|v| v.as_str()).unwrap_or("ninguna");
        if !["ninguna", "alerta", "error"].contains(&accion) {
            return Err("la acción al faltar un puerto no es válida".into());
        }
    }
    if tipo == "webservice" {
        let cabeceras = opciones.get("cabeceras")
            .and_then(|v| v.as_str()).unwrap_or("");
        for linea in cabeceras.lines() {
            let linea = linea.trim();
            if linea.is_empty() { continue; }
            let Some((nombre, valor)) = linea.split_once(':') else {
                return Err("hay una cabecera sin formato «Nombre: valor»".into());
            };
            if nombre.trim().is_empty() || valor.trim().is_empty()
                || nombre.chars().any(|c| c.is_control() || c == ' ') {
                return Err("hay una cabecera sin formato «Nombre: valor»".into());
            }
        }
        let cuerpo = opciones.get("cuerpo")
            .and_then(|v| v.as_str()).unwrap_or("");
        if cuerpo.len() > 65536 {
            return Err("el cuerpo es demasiado grande (máx. 64 KB)".into());
        }
    }
    Ok((tipo, destino))
}

/// Task guardar_comprobacion: crea o modifica una comprobación
/// periódica. Sin config (o con destino vacío) sobre una existente
/// se mantiene la configuración guardada tal cual: el centro nunca
/// la recibe de vuelta, así que editar nombre/cadencia no la pisa.
pub fn guardar_herramienta(bd: &rusqlite::Connection, comando: &Value) -> Value {
    crear_tablas(bd);
    let nombre = match nombre_valido(&texto(comando, "nombre")) {
        Ok(n) => n,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let (tipo_prog, segundos) = programacion(comando);
    let id_pedido = texto(comando, "id");
    let existente: Option<(String, String)> = if id_valido(&id_pedido) {
        use rusqlite::OptionalExtension;
        bd.query_row(
            "SELECT nombre, config FROM herramientas_programadas WHERE id=?1",
            rusqlite::params![id_pedido],
            |f| Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?)),
        ).optional().ok().flatten()
    } else { None };
    let config_nueva = comando.get("config")
        .filter(|c| !texto(c, "destino").is_empty());
    let (id, creada, config, tipo) = match (&existente, config_nueva) {
        (Some(_), None) => {
            // Mantener la configuración guardada.
            let config: Value = serde_json::from_str(&existente.unwrap().1)
                .unwrap_or_else(|_| json!({}));
            let tipo = texto(&config, "tipo");
            (id_pedido.clone(), false, config, tipo)
        }
        (_, Some(config)) => {
            let (tipo, _) = match validar_config(config) {
                Ok(v) => v,
                Err(e) => return json!({ "ok": false, "error": e }),
            };
            let id = if existente.is_some() {
                id_pedido.clone()
            } else {
                nuevo_id("h")
            };
            (id, existente.is_none(), config.clone(), tipo)
        }
        (None, None) => {
            return json!({ "ok": false,
                "error": "escribe el destino de la comprobación" });
        }
    };
    // Al guardar corre ya (siguiente ciclo) y luego a su cadencia.
    let ahora = chrono::Utc::now().to_rfc3339();
    let resultado = bd.execute(
        "INSERT INTO herramientas_programadas
            (id, nombre, config, intervalo_seg, activa, creado_en,
             programacion_tipo, proxima_ejecucion)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?5)
         ON CONFLICT(id) DO UPDATE SET nombre=?2, config=?3,
            intervalo_seg=?4, activa=1, programacion_tipo=?6,
            proxima_ejecucion=?5",
        rusqlite::params![id, nombre, config.to_string(), segundos,
                          ahora, tipo_prog]);
    match resultado {
        Ok(_) => json!({ "ok": true, "id": id, "creada": creada,
                         "tipo": tipo }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

/// Task guardar_consulta_bd_programada: crea o modifica una query
/// SELECT programada sobre un recurso BD de este servidor. Sin
/// query sobre una existente se mantiene la guardada (el centro
/// nunca la recibe de vuelta).
pub fn guardar_consulta(bd: &rusqlite::Connection, comando: &Value) -> Value {
    crear_tablas(bd);
    let nombre = match nombre_valido(&texto(comando, "nombre")) {
        Ok(n) => n,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let recurso_id = texto(comando, "recurso_id");
    // El recurso tiene que existir en este agente.
    if bd::cargar_recurso(bd, &json!({ "recurso_id": recurso_id })).is_err() {
        return json!({ "ok": false,
            "error": "ese recurso de base de datos no está en este servidor" });
    }
    let (tipo_prog, segundos) = programacion(comando);
    let id_pedido = texto(comando, "id");
    let existente: Option<String> = if id_valido(&id_pedido) {
        use rusqlite::OptionalExtension;
        bd.query_row(
            "SELECT query FROM consultas_bd_programadas WHERE id=?1",
            rusqlite::params![id_pedido],
            |f| f.get::<_, String>(0),
        ).optional().ok().flatten()
    } else { None };
    let query_pedida = comando.get("query")
        .and_then(|v| v.as_str()).unwrap_or("");
    let (id, creada, query) = if !query_pedida.trim().is_empty() {
        // Solo SELECT: se valida al guardar y otra vez al ejecutar.
        match bd::validar_query_select(query_pedida) {
            Ok(_) => {}
            Err(e) => return json!({ "ok": false, "error": e }),
        }
        let id = if existente.is_some() { id_pedido.clone() }
                 else { nuevo_id("q") };
        (id, existente.is_none(), query_pedida.trim().to_string())
    } else if let Some(query) = existente {
        (id_pedido.clone(), false, query)
    } else {
        return json!({ "ok": false,
            "error": "escribe la query SELECT que quieres programar" });
    };
    let ahora = chrono::Utc::now().to_rfc3339();
    let resultado = bd.execute(
        "INSERT INTO consultas_bd_programadas
            (id, nombre, recurso_id, query, programacion_tipo,
             intervalo_seg, activa, proxima_ejecucion, creado_en)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)
         ON CONFLICT(id) DO UPDATE SET nombre=?2, recurso_id=?3,
            query=?4, programacion_tipo=?5, intervalo_seg=?6,
            activa=1, proxima_ejecucion=?7",
        rusqlite::params![id, nombre, recurso_id, query, tipo_prog,
                          segundos, ahora]);
    match resultado {
        Ok(_) => json!({ "ok": true, "id": id, "creada": creada }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

/// Task borrar_comprobacion / borrar_consulta_bd_programada.
/// Devuelve el tipo (o el recurso) para la auditoría del centro,
/// sin contenido.
pub fn borrar_herramienta(bd: &rusqlite::Connection, comando: &Value) -> Value {
    crear_tablas(bd);
    let id = texto(comando, "id");
    use rusqlite::OptionalExtension;
    let config: Option<String> = bd.query_row(
        "SELECT config FROM herramientas_programadas WHERE id=?1",
        rusqlite::params![id], |f| f.get::<_, String>(0),
    ).optional().ok().flatten();
    let tipo = config
        .and_then(|c| serde_json::from_str::<Value>(&c).ok())
        .map(|c| texto(&c, "tipo")).unwrap_or_default();
    match bd.execute("DELETE FROM herramientas_programadas WHERE id=?1",
                     rusqlite::params![id]) {
        Ok(n) => json!({ "ok": true, "existia": n > 0, "tipo": tipo }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

pub fn borrar_consulta(bd: &rusqlite::Connection, comando: &Value) -> Value {
    crear_tablas(bd);
    let id = texto(comando, "id");
    use rusqlite::OptionalExtension;
    let recurso_id: Option<String> = bd.query_row(
        "SELECT recurso_id FROM consultas_bd_programadas WHERE id=?1",
        rusqlite::params![id], |f| f.get::<_, String>(0),
    ).optional().ok().flatten();
    match bd.execute("DELETE FROM consultas_bd_programadas WHERE id=?1",
                     rusqlite::params![id]) {
        Ok(n) => json!({ "ok": true, "existia": n > 0,
                         "recurso_id": recurso_id }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

/// Resumen saneado del último resultado para listar/estado: sin
/// destino, cabeceras, cuerpo ni query. El resultado guardado ya
/// es el resumen (ver resumir_herramienta), así que basta leerlo.
fn ultimo_resumen(guardado: Option<String>) -> Value {
    guardado
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null)
}

/// Task listar_comprobaciones: bloques configurados en este
/// servidor para la pantalla de Configuración. Solo metadatos y
/// último estado resumido: ni destino, ni cabeceras/cuerpo, ni
/// query salen del agente. Incluye los recursos BD (id, nombre,
/// tipo) para elegir sobre cuál corre una query.
pub fn listar(bd: &rusqlite::Connection) -> Value {
    crear_tablas(bd);
    let mut comprobaciones = Vec::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT id, nombre, config, programacion_tipo, intervalo_seg,
                ultima_ejecucion, ultimo_resultado
         FROM herramientas_programadas WHERE activa=1 ORDER BY creado_en") {
        let filas = stmt.query_map([], |f| {
            Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                f.get::<_, String>(2)?, f.get::<_, String>(3)?,
                f.get::<_, i64>(4)?, f.get::<_, Option<String>>(5)?,
                f.get::<_, Option<String>>(6)?))
        });
        if let Ok(filas) = filas {
            for (id, nombre, config, tipo_prog, segundos, ultima, resultado)
                    in filas.flatten() {
                let config_json: Value =
                    serde_json::from_str(&config).unwrap_or_else(|_| json!({}));
                let tipo = texto(&config_json, "tipo");
                // Puertos y acción no son secreto: vuelven para
                // poder editarlos (el resto de destinos, no).
                let (puertos, accion) = if tipo == "puertos" {
                    (json!(texto(&config_json, "destino")),
                     json!(herramientas::accion_puertos(
                         config_json.get("opciones")
                             .unwrap_or(&Value::Null))))
                } else { (Value::Null, Value::Null) };
                comprobaciones.push(json!({
                    "id": id, "nombre": nombre, "tipo": tipo,
                    "puertos": puertos, "accion": accion,
                    "programacion": programacion_json(&tipo_prog, segundos),
                    "ultima_ejecucion": ultima,
                    "ultimo": ultimo_resumen(resultado),
                }));
            }
        }
    }
    let mut consultas = Vec::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT q.id, q.nombre, q.recurso_id, q.programacion_tipo,
                q.intervalo_seg, q.ultima_ejecucion, q.ultimo_resultado,
                r.nombre, r.tipo
         FROM consultas_bd_programadas q
         LEFT JOIN recursos_bd r ON r.id = q.recurso_id
         WHERE q.activa=1 ORDER BY q.creado_en") {
        let filas = stmt.query_map([], |f| {
            Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                f.get::<_, String>(2)?, f.get::<_, String>(3)?,
                f.get::<_, i64>(4)?, f.get::<_, Option<String>>(5)?,
                f.get::<_, Option<String>>(6)?,
                f.get::<_, Option<String>>(7)?,
                f.get::<_, Option<String>>(8)?))
        });
        if let Ok(filas) = filas {
            for (id, nombre, recurso_id, tipo_prog, segundos, ultima,
                 resultado, recurso_nombre, recurso_tipo) in filas.flatten() {
                // Del resultado guardado solo el resumen, sin filas.
                let ultimo = ultimo_resumen(resultado);
                consultas.push(json!({
                    "id": id, "nombre": nombre, "recurso_id": recurso_id,
                    "recurso_nombre": recurso_nombre,
                    "recurso_tipo": recurso_tipo,
                    "programacion": programacion_json(&tipo_prog, segundos),
                    "ultima_ejecucion": ultima,
                    "ultimo": if ultimo.is_null() { Value::Null } else {
                        json!({
                            "ok": ultimo.get("ok").cloned()
                                .unwrap_or(Value::Null),
                            "resumen": ultimo.get("resumen").cloned()
                                .unwrap_or(Value::Null),
                            "error": ultimo.get("error").cloned()
                                .unwrap_or(Value::Null),
                            "fecha": ultimo.get("fecha").cloned()
                                .unwrap_or(Value::Null),
                            "duracion_ms": ultimo.get("duracion_ms").cloned()
                                .unwrap_or(Value::Null),
                        })
                    },
                }));
            }
        }
    }
    let recursos = bd::listar_recursos(bd);
    json!({
        "ok": true,
        "comprobaciones": comprobaciones,
        "consultas": consultas,
        "recursos": recursos.get("recursos").cloned()
            .unwrap_or_else(|| json!([])),
    })
}

/// Quita del texto cualquier rastro de la configuración (destino,
/// texto esperado, cabeceras) antes de que el resumen salga del
/// agente, y lo recorta.
fn sanear(valor: &str, config: &Value) -> String {
    sanear_con_limite(valor, config, 300)
}

fn sanear_con_limite(valor: &str, config: &Value, max: usize) -> String {
    let mut limpio = valor.to_string();
    // En puertos el «destino» es la lista de puertos, que sí se
    // enseña en el resumen y la salida: no es secreto.
    let destino = if texto(config, "tipo") == "puertos" {
        String::new()
    } else { texto(config, "destino") };
    if !destino.is_empty() {
        limpio = limpio.replace(&destino, "el destino");
    }
    let opciones = config.get("opciones").cloned().unwrap_or_else(|| json!({}));
    for clave in ["texto_esperado", "texto_enviar", "sni"] {
        let valor = texto(&opciones, clave);
        if valor.len() >= 3 {
            limpio = limpio.replace(&valor, "…");
        }
    }
    if let Some(cabeceras) = opciones.get("cabeceras")
        .and_then(|v| v.as_str()) {
        for linea in cabeceras.lines() {
            if let Some((_, valor)) = linea.split_once(':') {
                let valor = valor.trim();
                if valor.len() >= 3 {
                    limpio = limpio.replace(valor, "…");
                    // También cada parte larga (p. ej. el token de
                    // «Bearer <token>») por si la salida lo trae solo.
                    for parte in valor.split_whitespace() {
                        if parte.len() >= 6 {
                            limpio = limpio.replace(parte, "…");
                        }
                    }
                }
            }
        }
    }
    limpio.chars().take(max).collect()
}

/// Salida de la última ejecución automática, como la de un
/// script programado: se guarda en el agente (ultimo_resultado)
/// y viaja en cada ciclo para su tarjeta en Estadísticas.
/// Saneada de destino y de los valores de la configuración
/// (cabeceras, texto esperado/enviado, SNI) y acotada.
fn salida_herramienta(config: &Value, resultado: &Value,
                      resumen: &str) -> String {
    let tipo = texto(config, "tipo");
    let campo = |clave: &str| resultado.get(clave)
        .and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let salida = match tipo.as_str() {
        "ping" => campo("salida"),
        "webservice" => {
            let cuerpo = campo("cuerpo");
            if cuerpo.is_empty() { resumen.to_string() }
            else { format!("{resumen}\n{cuerpo}") }
        }
        "https" => {
            let mut lineas = vec![resumen.to_string()];
            if let Some(tls) = resultado.get("version_tls")
                .and_then(|v| v.as_str()) {
                lineas.push(format!("TLS: {tls}"));
            }
            if let Some(cifrado) = resultado.get("cifrado")
                .and_then(|v| v.as_str()) {
                lineas.push(format!("Cifrado: {cifrado}"));
            }
            if let Some(codigo) = resultado.get("codigo_http")
                .and_then(|v| v.as_i64()) {
                lineas.push(format!("HTTP: {codigo}"));
            }
            if let Some(hsts) = resultado.get("hsts")
                .and_then(|v| v.as_bool()) {
                lineas.push(format!("HSTS: {}",
                    if hsts { "sí" } else { "no" }));
            }
            lineas.join("\n")
        }
        "telnet" => {
            let banner = campo("banner");
            let respuesta = campo("respuesta");
            match (banner.is_empty(), respuesta.is_empty()) {
                (false, false) => format!("{banner}\n{respuesta}"),
                (false, true) => banner,
                (true, false) => respuesta,
                (true, true) => resumen.to_string(),
            }
        }
        "puertos" => campo("salida"),
        _ => resumen.to_string(),
    };
    let salida = if salida.trim().is_empty() {
        resultado.get("error").and_then(|v| v.as_str())
            .unwrap_or(resumen).to_string()
    } else { salida };
    sanear_con_limite(&salida, config, 4000)
}

/// Estado resumido de una ejecución de herramienta: lo único que
/// se guarda como último resultado y lo único que viaja al centro
/// en el ciclo, incluida la salida de la última automática.
fn resumir_herramienta(config: &Value, resultado: &Value) -> Value {
    let tipo = texto(config, "tipo");
    let mut ok = resultado.get("ok").and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut avisos: Vec<String> = resultado.get("avisos")
        .and_then(|v| v.as_array())
        .map(|lista| lista.iter()
            .filter_map(|a| a.as_str().map(|t| sanear(t, config)))
            .take(5).collect())
        .unwrap_or_default();
    let dias_certificado = if tipo == "https" {
        resultado.get("certificado")
            .and_then(|c| c.get("dias_restantes"))
            .and_then(|v| v.as_i64())
    } else { None };
    // Caducidad próxima: a 3 días o menos cuenta como fallo (alerta
    // con la regla de 5 minutos); a menos de 14, aviso visible.
    if let Some(dias) = dias_certificado {
        if dias <= 3 && ok {
            ok = false;
            avisos.push(format!(
                "El certificado caduca en {dias} días."));
        } else if dias < 14 && ok
            && !avisos.iter().any(|a| a.contains("caduca")) {
            avisos.push(format!(
                "El certificado caduca en {dias} días."));
        }
    }
    let resumen = match tipo.as_str() {
        "telnet" => if ok {
            format!("Conectado en {} ms",
                resultado.get("tcp_ms").and_then(|v| v.as_u64())
                    .unwrap_or(0))
        } else {
            "No conecta".to_string()
        },
        _ => resultado.get("resumen").and_then(|v| v.as_str())
            .map(|t| sanear(t, config))
            .unwrap_or_else(|| if ok { "Correcto".into() }
                              else { "Ha fallado".into() }),
    };
    let salida = salida_herramienta(config, resultado, &resumen);
    json!({
        "ok": ok,
        "resumen": resumen,
        "salida": salida,
        "error": resultado.get("error").and_then(|v| v.as_str())
            .map(|t| sanear(t, config)),
        "avisos": avisos,
        "duracion_ms": resultado.get("duracion_ms").cloned()
            .unwrap_or(Value::Null),
        "dias_certificado": dias_certificado,
        // Solo puertos: qué hacer si falta (ninguna/alerta/error).
        "nivel_alerta": if tipo == "puertos" {
            json!(herramientas::accion_puertos(
                config.get("opciones").unwrap_or(&Value::Null)))
        } else { Value::Null },
        "fecha": resultado.get("ejecutado_en").cloned()
            .unwrap_or_else(|| json!(chrono::Utc::now().to_rfc3339())),
    })
}

/// Estado resumido de una query: resultado acotado para
/// Estadísticas (columnas/filas) o el error. La query no viaja.
fn resumir_consulta(resultado: &Value, duracion_ms: u64) -> Value {
    let ok = resultado.get("ok").and_then(|v| v.as_bool())
        .unwrap_or(false);
    let filas_total = resultado.get("filas_total")
        .and_then(|v| v.as_u64()).unwrap_or(0);
    json!({
        "ok": ok,
        "resumen": if ok {
            if filas_total == 1 { "1 fila".to_string() }
            else { format!("{filas_total} filas") }
        } else { "La query ha fallado".to_string() },
        "error": resultado.get("error").cloned().unwrap_or(Value::Null),
        "avisos": [],
        "duracion_ms": duracion_ms,
        "dias_certificado": Value::Null,
        "fecha": chrono::Utc::now().to_rfc3339(),
        "columnas": resultado.get("columnas").cloned()
            .unwrap_or_else(|| json!([])),
        "filas": resultado.get("filas").cloned()
            .unwrap_or_else(|| json!([])),
        "filas_total": filas_total,
        "truncada": resultado.get("truncada").and_then(|v| v.as_bool())
            .unwrap_or(false),
    })
}

/// Estado de todas las comprobaciones y queries para el ciclo de
/// 10 s: lista unificada y resumida. Lista vacía si no hay ninguna
/// (el centro limpia y las alertas de las borradas desaparecen).
pub fn estado_para_centro() -> Value {
    let Some(bd) = abrir() else { return json!([]) };
    estado_desde(&bd)
}

fn estado_desde(bd: &rusqlite::Connection) -> Value {
    crear_tablas(bd);
    let corriendo = en_curso().lock().unwrap().clone();
    let mut estado = Vec::new();
    if let Ok(mut stmt) = bd.prepare(
        "SELECT id, nombre, config, programacion_tipo, intervalo_seg,
                ultima_ejecucion, ultimo_resultado
         FROM herramientas_programadas WHERE activa=1 ORDER BY creado_en") {
        let filas = stmt.query_map([], |f| {
            Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                f.get::<_, String>(2)?, f.get::<_, String>(3)?,
                f.get::<_, i64>(4)?, f.get::<_, Option<String>>(5)?,
                f.get::<_, Option<String>>(6)?))
        });
        if let Ok(filas) = filas {
            for (id, nombre, config, tipo_prog, segundos, ultima, resultado)
                    in filas.flatten() {
                let tipo = serde_json::from_str::<Value>(&config)
                    .map(|c| texto(&c, "tipo")).unwrap_or_default();
                let ultimo = ultimo_resumen(resultado);
                estado.push(json!({
                    "id": id, "clase": "herramienta", "nombre": nombre,
                    "tipo": tipo,
                    "programacion": programacion_json(&tipo_prog, segundos),
                    "en_curso": corriendo.contains(&id),
                    "ultima_ejecucion": ultima,
                    "ok": ultimo.get("ok").cloned().unwrap_or(Value::Null),
                    "resumen": ultimo.get("resumen").cloned()
                        .unwrap_or(Value::Null),
                    "salida": ultimo.get("salida").cloned()
                        .unwrap_or(Value::Null),
                    "error": ultimo.get("error").cloned()
                        .unwrap_or(Value::Null),
                    "avisos": ultimo.get("avisos").cloned()
                        .unwrap_or_else(|| json!([])),
                    "duracion_ms": ultimo.get("duracion_ms").cloned()
                        .unwrap_or(Value::Null),
                    "dias_certificado": ultimo.get("dias_certificado")
                        .cloned().unwrap_or(Value::Null),
                    "nivel_alerta": ultimo.get("nivel_alerta")
                        .cloned().unwrap_or(Value::Null),
                    "fecha": ultimo.get("fecha").cloned()
                        .unwrap_or(Value::Null),
                }));
            }
        }
    }
    if let Ok(mut stmt) = bd.prepare(
        "SELECT q.id, q.nombre, q.programacion_tipo, q.intervalo_seg,
                q.ultima_ejecucion, q.ultimo_resultado, r.nombre, r.tipo
         FROM consultas_bd_programadas q
         LEFT JOIN recursos_bd r ON r.id = q.recurso_id
         WHERE q.activa=1 ORDER BY q.creado_en") {
        let filas = stmt.query_map([], |f| {
            Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                f.get::<_, String>(2)?, f.get::<_, i64>(3)?,
                f.get::<_, Option<String>>(4)?,
                f.get::<_, Option<String>>(5)?,
                f.get::<_, Option<String>>(6)?,
                f.get::<_, Option<String>>(7)?))
        });
        if let Ok(filas) = filas {
            for (id, nombre, tipo_prog, segundos, ultima, resultado,
                 recurso_nombre, recurso_tipo) in filas.flatten() {
                let ultimo = ultimo_resumen(resultado);
                estado.push(json!({
                    "id": id, "clase": "consulta_bd", "nombre": nombre,
                    "tipo": "query_bd",
                    "recurso_nombre": recurso_nombre,
                    "recurso_tipo": recurso_tipo,
                    "programacion": programacion_json(&tipo_prog, segundos),
                    "en_curso": corriendo.contains(&id),
                    "ultima_ejecucion": ultima,
                    "ok": ultimo.get("ok").cloned().unwrap_or(Value::Null),
                    "resumen": ultimo.get("resumen").cloned()
                        .unwrap_or(Value::Null),
                    "error": ultimo.get("error").cloned()
                        .unwrap_or(Value::Null),
                    "avisos": ultimo.get("avisos").cloned()
                        .unwrap_or_else(|| json!([])),
                    "duracion_ms": ultimo.get("duracion_ms").cloned()
                        .unwrap_or(Value::Null),
                    "dias_certificado": Value::Null,
                    "fecha": ultimo.get("fecha").cloned()
                        .unwrap_or(Value::Null),
                    "columnas": ultimo.get("columnas").cloned()
                        .unwrap_or_else(|| json!([])),
                    "filas": ultimo.get("filas").cloned()
                        .unwrap_or_else(|| json!([])),
                    "filas_total": ultimo.get("filas_total").cloned()
                        .unwrap_or_else(|| json!(0)),
                    "truncada": ultimo.get("truncada").cloned()
                        .unwrap_or_else(|| json!(false)),
                }));
            }
        }
    }
    json!(estado)
}

/// Revisa en cada ciclo qué toca ejecutar y lo lanza en su tarea.
/// La próxima ejecución se adelanta al reclamarla: si tarda más
/// que su intervalo, la siguiente se salta sin hacer cola.
pub fn revisar_programadas() {
    let Some(bd) = abrir() else { return };
    let ahora = chrono::Utc::now();
    // (clase, id, config o (recurso_id, query))
    let mut debidas: Vec<(String, String, Value)> = Vec::new();
    for (tabla, clase) in [("herramientas_programadas", "herramienta"),
                           ("consultas_bd_programadas", "consulta_bd")] {
        let sql = if clase == "herramienta" {
            format!("SELECT id, config, programacion_tipo, intervalo_seg,
                            proxima_ejecucion
                     FROM {tabla} WHERE activa=1")
        } else {
            format!("SELECT id, recurso_id, query, programacion_tipo,
                            intervalo_seg, proxima_ejecucion
                     FROM {tabla} WHERE activa=1")
        };
        let Ok(mut stmt) = bd.prepare(&sql) else { continue };
        let filas: Vec<Vec<Value>> = match stmt.query_map([], |f| {
            let mut fila = Vec::new();
            for i in 0..6 {
                fila.push(match f.get::<_, Option<String>>(i) {
                    Ok(v) => json!(v),
                    Err(_) => match f.get::<_, Option<i64>>(i) {
                        Ok(v) => json!(v),
                        Err(_) => Value::Null,
                    },
                });
            }
            Ok(fila)
        }) {
            Ok(filas) => filas.flatten().collect(),
            Err(_) => Vec::new(),
        };
        drop(stmt);
        for fila in filas {
            let (id, datos, tipo_prog, segundos, proxima) =
                if clase == "herramienta" {
                    (fila[0].as_str().unwrap_or("").to_string(),
                     json!({ "config": fila[1].as_str().unwrap_or("{}") }),
                     fila[2].as_str().unwrap_or("intervalo").to_string(),
                     fila[3].as_i64().unwrap_or(300),
                     fila[4].as_str().map(|t| t.to_string()))
                } else {
                    (fila[0].as_str().unwrap_or("").to_string(),
                     json!({ "recurso_id": fila[1].as_str().unwrap_or(""),
                             "query": fila[2].as_str().unwrap_or("") }),
                     fila[3].as_str().unwrap_or("intervalo").to_string(),
                     fila[4].as_i64().unwrap_or(300),
                     fila[5].as_str().map(|t| t.to_string()))
                };
            // En manual no corre sola nunca (pausada).
            let toca = tipo_prog != "manual"
                && (tipo_prog == "ciclo" || proxima.as_deref()
                .and_then(|f| chrono::DateTime::parse_from_rfc3339(f).ok())
                .map(|f| f.with_timezone(&chrono::Utc) <= ahora)
                .unwrap_or(true));
            if !toca { continue; }
            // Reclamar: próxima = ahora + intervalo (en ciclo no
            // hace falta, toca siempre; se deja para el listado).
            let siguiente = (ahora + chrono::Duration::seconds(
                segundos.clamp(10, 2_592_000))).to_rfc3339();
            let _ = bd.execute(
                &format!("UPDATE {tabla} SET proxima_ejecucion=?1 WHERE id=?2"),
                rusqlite::params![siguiente, id]);
            if en_curso().lock().unwrap().contains(&id) {
                // Sigue en marcha: esta se salta, sin cola.
                continue;
            }
            debidas.push((clase.to_string(), id, datos));
        }
    }
    for (clase, id, datos) in debidas {
        en_curso().lock().unwrap().insert(id.clone());
        tokio::spawn(async move {
            ejecutar_una(&clase, &id, &datos).await;
            en_curso().lock().unwrap().remove(&id);
        });
    }
}

async fn ejecutar_una(clase: &str, id: &str, datos: &Value) {
    let inicio = std::time::Instant::now();
    let resumen = if clase == "herramienta" {
        let config: Value = datos.get("config").and_then(|v| v.as_str())
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_else(|| json!({}));
        // Tope total: una comprobación colgada no bloquea su hueco
        // para siempre (las herramientas ya tienen sus timeouts).
        let resultado = match tokio::time::timeout(
            std::time::Duration::from_secs(120),
            herramientas::ejecutar(&config)).await {
            Ok(r) => r,
            Err(_) => json!({ "ok": false,
                "error": "la comprobación tardó demasiado y se canceló",
                "ejecutado_en": chrono::Utc::now().to_rfc3339() }),
        };
        resumir_herramienta(&config, &resultado)
    } else {
        let recurso_id = texto(datos, "recurso_id");
        let query = datos.get("query").and_then(|v| v.as_str())
            .unwrap_or("").to_string();
        let resultado = match abrir().and_then(|bd| {
            bd::cargar_recurso(&bd, &json!({ "recurso_id": recurso_id })).ok()
        }) {
            Some(conexion) => {
                bd::ejecutar_query_select(conexion, query).await
            }
            None => json!({ "ok": false,
                "error": "el recurso de base de datos ya no está en este servidor" }),
        };
        resumir_consulta(&resultado, inicio.elapsed().as_millis() as u64)
    };
    if let Some(bd) = abrir() {
        let tabla = if clase == "herramienta" {
            "herramientas_programadas"
        } else {
            "consultas_bd_programadas"
        };
        let _ = bd.execute(
            &format!("UPDATE {tabla} SET ultimo_resultado=?1,
                      ultima_ejecucion=?2 WHERE id=?3"),
            rusqlite::params![resumen.to_string(),
                              chrono::Utc::now().to_rfc3339(), id]);
    }
    println!("Comprobación {id} ({clase}) ejecutada: {} en {} ms.",
             if resumen["ok"].as_bool() == Some(true) { "ok" } else { "fallo" },
             inicio.elapsed().as_millis());
}

/// Task ejecutar_comprobacion_ahora: ejecuta a petición una
/// comprobación o query en cadencia manual (el icono de ejecutar
/// de su tarjeta en Monitorización). Solo manual: las periódicas
/// corren solas a su cadencia. Guarda el resultado como último
/// (igual que una automática) y devuelve el estado resumido
/// completo para que el centro pinte la tarjeta sin esperar al
/// siguiente ciclo. Sin contenido: ni destino ni query salen.
pub async fn ejecutar_ahora(comando: &Value) -> Value {
    let clase = texto(comando, "clase");
    let id = texto(comando, "id");
    if clase != "herramienta" && clase != "consulta_bd" || !id_valido(&id) {
        return json!({ "ok": false,
            "error": "la comprobación no es válida" });
    }
    let Some(bd) = abrir() else {
        return json!({ "ok": false,
            "error": "el agente no pudo abrir su base local" });
    };
    use rusqlite::OptionalExtension;
    // (datos para ejecutar_una, cadencia, nombre)
    let fila: Option<(Value, String, String)> = if clase == "herramienta" {
        bd.query_row(
            "SELECT config, programacion_tipo, nombre
             FROM herramientas_programadas WHERE id=?1 AND activa=1",
            rusqlite::params![id],
            |f| Ok((json!({ "config": f.get::<_, String>(0)? }),
                    f.get::<_, String>(1)?, f.get::<_, String>(2)?)),
        ).optional().ok().flatten()
    } else {
        bd.query_row(
            "SELECT recurso_id, query, programacion_tipo, nombre
             FROM consultas_bd_programadas WHERE id=?1 AND activa=1",
            rusqlite::params![id],
            |f| Ok((json!({ "recurso_id": f.get::<_, String>(0)?,
                            "query": f.get::<_, String>(1)? }),
                    f.get::<_, String>(2)?, f.get::<_, String>(3)?)),
        ).optional().ok().flatten()
    };
    let Some((datos, tipo_prog, nombre)) = fila else {
        return json!({ "ok": false,
            "error": "esa comprobación ya no existe en este servidor" });
    };
    if tipo_prog != "manual" {
        return json!({ "ok": false, "error":
            "solo se puede ejecutar a mano una comprobación en modo manual" });
    }
    if !en_curso().lock().unwrap().insert(id.clone()) {
        return json!({ "ok": false,
            "error": "ya se está ejecutando" });
    }
    ejecutar_una(&clase, &id, &datos).await;
    en_curso().lock().unwrap().remove(&id);
    let estado = estado_desde(&bd);
    let item = estado.as_array()
        .and_then(|lista| lista.iter()
            .find(|i| i.get("id").and_then(|v| v.as_str()) == Some(&id)
                      && i.get("clase").and_then(|v| v.as_str())
                          == Some(&clase)))
        .cloned().unwrap_or(Value::Null);
    json!({
        "ok": true,
        "nombre": nombre,
        "resultado_ok": item.get("ok").cloned().unwrap_or(Value::Null),
        "resumen": item.get("resumen").cloned().unwrap_or(Value::Null),
        "estado": estado,
    })
}

#[cfg(test)]
mod pruebas {
    use super::*;

    fn bd_memoria() -> rusqlite::Connection {
        let bd = rusqlite::Connection::open_in_memory().unwrap();
        crear_tablas(&bd);
        bd
    }

    #[test]
    fn guardar_listar_sin_contenido_y_mantener_config() {
        let bd = bd_memoria();
        let r = guardar_herramienta(&bd, &json!({
            "nombre": "API principal",
            "config": { "tipo": "webservice",
                        "destino": "https://secreto.example.com/api",
                        "opciones": { "metodo": "GET",
                            "cabeceras": "Authorization: Bearer token123" } },
            "programacion": { "tipo": "intervalo", "segundos": 300 },
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["creada"], json!(true));
        let id = r["id"].as_str().unwrap().to_string();
        let lista = listar(&bd);
        let texto_lista = lista.to_string();
        assert!(!texto_lista.contains("secreto.example.com"), "{lista}");
        assert!(!texto_lista.contains("token123"), "{lista}");
        assert_eq!(lista["comprobaciones"][0]["tipo"], json!("webservice"));
        // Editar nombre/cadencia sin config mantiene la guardada.
        let r = guardar_herramienta(&bd, &json!({
            "id": id, "nombre": "API renombrada",
            "programacion": { "tipo": "ciclo", "segundos": 10 },
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["creada"], json!(false));
        let config: String = bd.query_row(
            "SELECT config FROM herramientas_programadas WHERE id=?1",
            rusqlite::params![id], |f| f.get(0)).unwrap();
        assert!(config.contains("secreto.example.com"));
        assert_eq!(borrar_herramienta(&bd, &json!({ "id": id }))["tipo"],
                   json!("webservice"));
        assert_eq!(listar(&bd)["comprobaciones"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn cadencia_manual_se_guarda_como_manual() {
        let bd = bd_memoria();
        let r = guardar_herramienta(&bd, &json!({
            "nombre": "Pausada",
            "config": { "tipo": "ping", "destino": "example.com",
                        "opciones": {} },
            "programacion": { "tipo": "manual", "segundos": 300 },
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        let lista = listar(&bd);
        assert_eq!(
            lista["comprobaciones"][0]["programacion"]["tipo"],
            json!("manual"), "{lista}");
    }

    #[test]
    fn guardar_consulta_exige_select_y_recurso() {
        let bd = bd_memoria();
        bd::asegurar_tabla_recursos(&bd).unwrap();
        let recurso = "123e4567-e89b-12d3-a456-426614174000";
        let r = bd::guardar_recurso(&bd, &json!({
            "recurso_id": recurso,
            "conexion": { "tipo": "sqlite", "nombre": "Local",
                          "ruta": "/tmp/no-importa.sqlite" },
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        // UPDATE rechazado al guardar.
        let r = guardar_consulta(&bd, &json!({
            "nombre": "Mala", "recurso_id": recurso,
            "query": "UPDATE t SET x=1",
            "programacion": { "tipo": "ciclo", "segundos": 10 },
        }));
        assert_eq!(r["ok"], json!(false), "{r}");
        let r = guardar_consulta(&bd, &json!({
            "nombre": "Conteo", "recurso_id": recurso,
            "query": "SELECT count(*) AS n FROM t",
            "programacion": { "tipo": "intervalo", "segundos": 60 },
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        let id = r["id"].as_str().unwrap().to_string();
        let lista = listar(&bd);
        assert!(!lista.to_string().contains("count(*)"), "{lista}");
        assert_eq!(lista["consultas"][0]["recurso_nombre"], json!("Local"));
        // Editar sin query la mantiene.
        let r = guardar_consulta(&bd, &json!({
            "id": id, "nombre": "Conteo 2", "recurso_id": recurso,
            "programacion": { "tipo": "ciclo", "segundos": 10 },
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        let query: String = bd.query_row(
            "SELECT query FROM consultas_bd_programadas WHERE id=?1",
            rusqlite::params![id], |f| f.get(0)).unwrap();
        assert!(query.contains("count(*)"));
        // Borrar el recurso se lleva sus queries.
        let r = bd::borrar_recurso(&bd, &json!({ "recurso_id": recurso }));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(listar(&bd)["consultas"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn resumen_sin_destino_ni_cabeceras() {
        let config = json!({
            "tipo": "webservice",
            "destino": "https://secreto.example.com/api",
            "opciones": { "cabeceras": "Authorization: Bearer token123",
                          "texto_esperado": "palabra-secreta" },
        });
        let resultado = json!({
            "ok": false,
            "resumen": "GET → 500 en 12 ms",
            "error": "no se pudo conectar a https://secreto.example.com/api",
            "avisos": ["La respuesta no contiene «palabra-secreta»."],
            "cabeceras": [{ "nombre": "x", "valor": "token123" }],
            "cuerpo": "cuerpo con token123 y palabra-secreta",
            "duracion_ms": 12,
            "ejecutado_en": "2026-12-21T20:00:00Z",
        });
        let resumen = resumir_herramienta(&config, &resultado);
        let texto = resumen.to_string();
        assert!(!texto.contains("secreto.example.com"), "{resumen}");
        assert!(!texto.contains("token123"), "{resumen}");
        assert!(!texto.contains("palabra-secreta"), "{resumen}");
        // La salida viaja, pero saneada de la configuración.
        assert!(resumen["salida"].as_str().unwrap()
            .contains("cuerpo con"), "{resumen}");
        assert_eq!(resumen["ok"], json!(false));
    }

    #[test]
    fn https_certificado_a_punto_de_caducar_es_fallo() {
        let config = json!({ "tipo": "https", "destino": "ejemplo.com",
                             "opciones": {} });
        let resultado = json!({
            "ok": true,
            "resumen": "Certificado válido, caduca en 2 días (TLSv1_3)",
            "certificado": { "dias_restantes": 2 },
            "avisos": [],
            "duracion_ms": 40,
        });
        let resumen = resumir_herramienta(&config, &resultado);
        assert_eq!(resumen["ok"], json!(false), "{resumen}");
        assert_eq!(resumen["dias_certificado"], json!(2));
    }
    #[tokio::test]
    async fn ciclo_completo_herramienta_y_query() {
        // BD local del agente y BD del recurso, en ficheros
        // temporales: guardar, revisar el ciclo y leer el estado
        // resumido que viajaría al centro.
        let dir = std::env::temp_dir()
            .join(format!("farant-test-comp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ruta_local = dir.join("historico.sqlite");
        let ruta_recurso = dir.join("recurso.sqlite");
        for ruta in [&ruta_local, &ruta_recurso] {
            let _ = std::fs::remove_file(ruta);
        }
        {
            let bd = rusqlite::Connection::open(&ruta_recurso).unwrap();
            bd.execute_batch(
                "CREATE TABLE pedidos (id INTEGER, estado TEXT); \
                 INSERT INTO pedidos VALUES (1, 'pendiente'), (2, 'enviado');")
                .unwrap();
        }
        fijar_ruta_bd(ruta_local.clone());
        let bd = rusqlite::Connection::open(&ruta_local).unwrap();
        crear_tablas(&bd);
        bd::asegurar_tabla_recursos(&bd).unwrap();
        let recurso = "123e4567-e89b-12d3-a456-426614174000";
        assert_eq!(bd::guardar_recurso(&bd, &json!({
            "recurso_id": recurso,
            "conexion": { "tipo": "sqlite", "nombre": "Tienda",
                          "ruta": ruta_recurso.to_string_lossy() },
        }))["ok"], json!(true));
        // Telnet a un puerto cerrado: fallo resumido sin destino.
        let escucha = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await.unwrap();
        let puerto = escucha.local_addr().unwrap().port();
        drop(escucha);
        let telnet_id = guardar_herramienta(&bd, &json!({
            "nombre": "Puerto tienda",
            "config": { "tipo": "telnet", "destino": "127.0.0.1",
                        "opciones": { "puerto": puerto,
                                      "timeout_s": 2,
                                      "espera_banner_ms": 0 } },
            "programacion": { "tipo": "ciclo", "segundos": 10 },
        }))["id"].as_str().unwrap().to_string();
        assert_eq!(guardar_consulta(&bd, &json!({
            "nombre": "Pendientes", "recurso_id": recurso,
            "query": "SELECT count(*) AS pendientes FROM pedidos \
                      WHERE estado = 'pendiente'",
            "programacion": { "tipo": "ciclo", "segundos": 10 },
        }))["ok"], json!(true));
        drop(bd);
        revisar_programadas();
        // Esperar a que terminen las dos ejecuciones.
        let mut estado = json!([]);
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            estado = estado_para_centro();
            let lista = estado.as_array().unwrap();
            if lista.len() == 2
                && lista.iter().all(|i| !i["ok"].is_null()) {
                break;
            }
        }
        let lista = estado.as_array().unwrap();
        assert_eq!(lista.len(), 2, "{estado}");
        let telnet = lista.iter()
            .find(|i| i["clase"] == "herramienta").unwrap();
        assert_eq!(telnet["ok"], json!(false), "{telnet}");
        assert_eq!(telnet["resumen"], json!("No conecta"));
        // La salida de la última automática viaja en el ciclo.
        assert!(telnet["salida"].as_str()
            .is_some_and(|t| !t.is_empty()), "{telnet}");
        assert!(!estado.to_string().contains("127.0.0.1"), "{estado}");
        let query = lista.iter()
            .find(|i| i["clase"] == "consulta_bd").unwrap();
        assert_eq!(query["ok"], json!(true), "{query}");
        assert_eq!(query["filas"], json!([[1]]));
        assert!(!estado.to_string().contains("SELECT"), "{estado}");
        // Ejecutar a mano una periódica se rechaza; una manual sí
        // corre a petición y guarda su resultado.
        let r = ejecutar_ahora(&json!({
            "clase": "herramienta", "id": telnet_id })).await;
        assert_eq!(r["ok"], json!(false), "{r}");
        let bd = rusqlite::Connection::open(&ruta_local).unwrap();
        let manual_id = guardar_herramienta(&bd, &json!({
            "nombre": "Puerto manual",
            "config": { "tipo": "telnet", "destino": "127.0.0.1",
                        "opciones": { "puerto": puerto,
                                      "timeout_s": 2,
                                      "espera_banner_ms": 0 } },
            "programacion": { "tipo": "manual", "segundos": 300 },
        }))["id"].as_str().unwrap().to_string();
        drop(bd);
        let r = ejecutar_ahora(&json!({
            "clase": "herramienta", "id": manual_id })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["resultado_ok"], json!(false), "{r}");
        let item = r["estado"].as_array().unwrap().iter()
            .find(|i| i["id"] == json!(manual_id)).unwrap();
        assert_eq!(item["ok"], json!(false), "{item}");
        assert!(!item["fecha"].is_null(), "{item}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
