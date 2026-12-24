// Puntos de monitorización por aplicación reconocida.
//
// La configuración (qué puntos, parámetros, ubicación y umbrales)
// vive en el JSON de aplicaciones_monitorizadas.configuracion, en
// este agente. En cada ciclo se recogen solo los puntos activos,
// respetando la cadencia de cada uno, se evalúan los umbrales y el
// resultado viaja al centro con el resto del ciclo. El histórico
// numérico se guarda en el SQLite local.
use serde_json::{json, Value};

fn asegurar_tablas(bd: &rusqlite::Connection) {
    let _ = bd.execute_batch(
        "CREATE TABLE IF NOT EXISTS puntos_estado (
            clave TEXT PRIMARY KEY,
            valor TEXT NOT NULL DEFAULT 'null',
            actualizado_en INTEGER NOT NULL DEFAULT 0,
            nivel TEXT NOT NULL DEFAULT '',
            nivel_desde INTEGER NOT NULL DEFAULT 0,
            contador_prev REAL,
            contador_en INTEGER NOT NULL DEFAULT 0,
            log_ruta TEXT NOT NULL DEFAULT '',
            log_desplazamiento INTEGER NOT NULL DEFAULT -1
        );
        CREATE TABLE IF NOT EXISTS puntos_historico (
            aplicacion_id TEXT NOT NULL,
            punto_id TEXT NOT NULL,
            fecha TEXT NOT NULL,
            valor REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_puntos_historico
            ON puntos_historico(aplicacion_id, punto_id, fecha);",
    );
}

fn ahora() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Nivel más grave que cumple el valor según los umbrales
/// configurados, con los minutos de espera de ese nivel.
fn evaluar(valor: f64, umbrales: &[Value]) -> Option<(String, i64)> {
    let mut peor: Option<(String, i64)> = None;
    for u in umbrales {
        let nivel = u.get("nivel").and_then(|v| v.as_str()).unwrap_or("");
        if nivel != "warning" && nivel != "error" { continue; }
        let Some(limite) = u.get("valor").and_then(|v| v.as_f64()) else { continue };
        let operador = u.get("operador").and_then(|v| v.as_str()).unwrap_or("mayor");
        let cumple = match operador {
            "menor" => valor < limite,
            "igual" => (valor - limite).abs() < f64::EPSILON,
            _ => valor > limite,
        };
        if !cumple { continue; }
        let minutos = u.get("minutos").and_then(|v| v.as_i64())
            .unwrap_or(5).clamp(0, 10_080);
        let gana = match &peor {
            None => true,
            Some((actual, _)) => nivel == "error" && actual != "error",
        };
        if gana { peor = Some((nivel.to_string(), minutos)); }
    }
    peor
}

/// Fichero real de una ubicación con posible `*`: el más reciente
/// que sigue el patrón, como en la monitorización de logs.
fn resolver_ubicacion(ubicacion: &str) -> Option<std::path::PathBuf> {
    let ruta = std::path::PathBuf::from(ubicacion.trim());
    if !ubicacion.contains('*') {
        return ruta.is_file().then_some(ruta);
    }
    let padre = ruta.parent()?.to_path_buf();
    let patron = ruta.file_name()?.to_string_lossy().to_string();
    let (antes, despues) = patron.split_once('*')?;
    let mut mejor: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entrada in std::fs::read_dir(&padre).ok()?.flatten() {
        let nombre = entrada.file_name().to_string_lossy().to_string();
        if nombre.starts_with(antes) && nombre.ends_with(despues) {
            if let Ok(meta) = entrada.metadata() {
                if meta.is_file() {
                    let modificado = meta.modified()
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    if mejor.as_ref().map(|(t, _)| modificado > *t).unwrap_or(true) {
                        mejor = Some((modificado, entrada.path()));
                    }
                }
            }
        }
    }
    mejor.map(|(_, r)| r)
}

/// Punto de log: líneas nuevas que contienen el patrón desde la
/// última lectura. La primera vez se empieza al final del fichero
/// (no se cuentan líneas viejas).
fn contar_log(bd: &rusqlite::Connection, clave: &str,
              ubicacion: &str, patron: &str) -> Result<f64, String> {
    use std::io::{Read, Seek, SeekFrom};
    let ruta = resolver_ubicacion(ubicacion).ok_or_else(|| format!(
        "sin activar: no existe el fichero {ubicacion} en este servidor"))?;
    let ruta_txt = ruta.to_string_lossy().to_string();
    let (ruta_prev, desplazamiento_prev): (String, i64) = bd.query_row(
        "SELECT log_ruta, log_desplazamiento FROM puntos_estado WHERE clave=?1",
        rusqlite::params![clave],
        |f| Ok((f.get(0)?, f.get(1)?)),
    ).unwrap_or_default();
    let mut fichero = std::fs::File::open(&ruta)
        .map_err(|e| format!("no se pudo leer {}: {e}", ruta.display()))?;
    let tamano = fichero.metadata().map(|m| m.len() as i64).unwrap_or(0);
    let mut desde = if ruta_prev == ruta_txt && desplazamiento_prev >= 0
        && desplazamiento_prev <= tamano {
        desplazamiento_prev
    } else if ruta_prev == ruta_txt && desplazamiento_prev > tamano {
        0 // rotado/truncado: se lee desde el principio
    } else {
        tamano // primera vez o fichero nuevo: solo líneas futuras
    };
    // Tope de lectura por ciclo para no frenar el agente con un log enorme.
    if tamano - desde > 4 * 1024 * 1024 { desde = tamano - 4 * 1024 * 1024; }
    let mut texto = String::new();
    if tamano > desde {
        fichero.seek(SeekFrom::Start(desde as u64))
            .map_err(|e| format!("no se pudo leer {}: {e}", ruta.display()))?;
        let mut bytes = Vec::new();
        fichero.read_to_end(&mut bytes)
            .map_err(|e| format!("no se pudo leer {}: {e}", ruta.display()))?;
        texto = String::from_utf8_lossy(&bytes).to_string();
    }
    let patron_min = patron.to_lowercase();
    let cuenta = if patron_min.is_empty() {
        texto.lines().count()
    } else {
        texto.lines()
            .filter(|l| l.to_lowercase().contains(&patron_min)).count()
    };
    let _ = bd.execute(
        "INSERT INTO puntos_estado (clave, log_ruta, log_desplazamiento) \
         VALUES (?1, ?2, ?3) ON CONFLICT(clave) DO UPDATE SET \
         log_ruta=excluded.log_ruta, \
         log_desplazamiento=excluded.log_desplazamiento",
        rusqlite::params![clave, ruta_txt, tamano],
    );
    Ok(cuenta as f64)
}

/// Estado de los puntos de todas las aplicaciones monitorizadas
/// para el ciclo. `aplicaciones` es la lista guardada tal cual
/// (id, nombre, configuracion).
pub fn estado_para_centro(bd: &rusqlite::Connection,
                          aplicaciones: &[crate::AplicacionMonitorizada])
    -> Value
{
    asegurar_tablas(bd);
    let ahora = ahora();
    let mut salida = Vec::new();
    for app in aplicaciones {
        let cfg = app.configuracion.get("puntos");
        let Some(cfg) = cfg else { continue };
        let puntos_cfg = cfg.get("puntos").and_then(|v| v.as_object());
        let Some(puntos_cfg) = puntos_cfg else { continue };
        let activos: Vec<(&String, &Value)> = puntos_cfg.iter()
            .filter(|(_, p)| p.get("activo").and_then(|v| v.as_bool())
                .unwrap_or(false))
            .collect();
        if activos.is_empty() { continue; }
        let aplicacion_id = app.configuracion.get("aplicacion_id")
            .and_then(|v| v.as_str()).unwrap_or("");
        // Recogida por fuente: PostgreSQL en una sola conexión.
        let mut valores_pg: Option<Result<Value, String>> = None;
        let mut valores_api: Option<Result<Value, String>> = None;
        let mut puntos = Vec::new();
        for (punto_id, punto_cfg) in activos {
            let clave = format!("{}:{punto_id}", app.id);
            let cadencia = punto_cfg.get("cadencia_seg")
                .and_then(|v| v.as_i64()).unwrap_or(10).clamp(10, 86_400);
            let (valor_prev, actualizado_en, nivel_prev, nivel_desde,
                 contador_prev, contador_en): (String, i64, String, i64,
                                               Option<f64>, i64) =
                bd.query_row(
                    "SELECT valor, actualizado_en, nivel, nivel_desde, \
                     contador_prev, contador_en FROM puntos_estado \
                     WHERE clave=?1",
                    rusqlite::params![clave],
                    |f| Ok((f.get(0)?, f.get(1)?, f.get(2)?, f.get(3)?,
                            f.get(4)?, f.get(5)?)),
                ).unwrap_or_else(|_| ("null".into(), 0, String::new(), 0, None, 0));
            let toca = actualizado_en == 0 || ahora - actualizado_en >= cadencia;
            let mut valor: Value = serde_json::from_str(&valor_prev)
                .unwrap_or(Value::Null);
            let mut error: Option<String> = None;
            if toca {
                let fuente = punto_cfg.get("fuente")
                    .and_then(|v| v.as_str()).unwrap_or("");
                let recogido: Result<Value, String> = match fuente {
                    "consulta" => {
                        if valores_pg.is_none() {
                            let recurso = cfg.get("recurso_bd_id")
                                .and_then(|v| v.as_str());
                            // El cliente síncrono de PostgreSQL hace
                            // block_on por dentro: dentro del runtime
                            // del ciclo panica («Cannot start a runtime
                            // from within a runtime»). Se recoge en un
                            // hilo propio con su conexión SQLite.
                            let recurso_hilo = recurso.map(|r| r.to_string());
                            let id_hilo = aplicacion_id.to_string();
                            valores_pg = Some(std::thread::spawn(move || {
                                let bd_hilo = crate::abrir_bd();
                                if id_hilo == "postgresql" {
                                    crate::bd::puntos_postgresql(
                                        &bd_hilo, recurso_hilo.as_deref())
                                } else {
                                    crate::bd::puntos_bd(
                                        &bd_hilo, recurso_hilo.as_deref(),
                                        &id_hilo)
                                }
                            }).join().unwrap_or_else(|_| Err(
                                "la recogida de puntos se interrumpió".into())));
                        }
                        match valores_pg.as_ref().unwrap() {
                            Ok(mapa) => Ok(mapa.get(punto_id.as_str())
                                .cloned().unwrap_or(Value::Null)),
                            Err(e) => Err(e.clone()),
                        }
                    }
                    "api" | "cli" => {
                        if valores_api.is_none() {
                            let comunes = cfg.get("parametros_comunes")
                                .cloned().unwrap_or(json!({}));
                            let id_hilo = aplicacion_id.to_string();
                            // Red local con espera corta, en hilo
                            // propio para no bloquear el ciclo si un
                            // endpoint tarda.
                            valores_api = Some(std::thread::spawn(move || {
                                crate::puntos_api::recoger(&id_hilo, &comunes)
                            }).join().unwrap_or_else(|_| Err(
                                "la recogida de puntos se interrumpió".into())));
                        }
                        match valores_api.as_ref().unwrap() {
                            Ok(mapa) => Ok(mapa.get(punto_id.as_str())
                                .cloned().unwrap_or(Value::Null)),
                            Err(e) => Err(e.clone()),
                        }
                    }
                    "log" => {
                        let ubicacion = punto_cfg.get("ubicacion")
                            .and_then(|v| v.as_str()).unwrap_or("");
                        let patron = punto_cfg.get("parametros")
                            .and_then(|p| p.get("patron"))
                            .and_then(|v| v.as_str()).unwrap_or("");
                        contar_log(bd, &clave, ubicacion, patron)
                            .map(|n| json!(n))
                    }
                    _ => Err("sin activar: este punto aún no se recoge en el agente".into()),
                };
                match recogido {
                    Ok(mut nuevo) => {
                        // Contador acumulado -> tasa por minuto.
                        if punto_cfg.get("es_contador")
                            .and_then(|v| v.as_bool()).unwrap_or(false) {
                            let crudo = nuevo.as_f64();
                            if let (Some(actual), Some(prev)) =
                                (nuevo.as_f64(), contador_prev) {
                                let minutos = ((ahora - contador_en) as f64 / 60.0)
                                    .max(1.0 / 6.0);
                                let delta = if actual >= prev {
                                    actual - prev
                                } else { actual }; // reinicio
                                nuevo = json!((delta / minutos * 100.0).round() / 100.0);
                            } else {
                                nuevo = json!(0);
                            }
                            let _ = bd.execute(
                                "INSERT INTO puntos_estado (clave, contador_prev, contador_en) \
                                 VALUES (?1, ?2, ?3) ON CONFLICT(clave) DO UPDATE SET \
                                 contador_prev=excluded.contador_prev, \
                                 contador_en=excluded.contador_en",
                                rusqlite::params![clave, crudo, ahora],
                            );
                        }
                        valor = nuevo;
                    }
                    Err(e) => {
                        error = Some(e);
                        valor = Value::Null;
                    }
                }
                let _ = bd.execute(
                    "INSERT INTO puntos_estado (clave, valor, actualizado_en) \
                     VALUES (?1, ?2, ?3) ON CONFLICT(clave) DO UPDATE SET \
                     valor=excluded.valor, actualizado_en=excluded.actualizado_en",
                    rusqlite::params![clave, valor.to_string(), ahora],
                );
                if let Some(numero) = valor.as_f64() {
                    let _ = bd.execute(
                        "INSERT INTO puntos_historico \
                         (aplicacion_id, punto_id, fecha, valor) \
                         VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![app.id, punto_id,
                            chrono::Utc::now().to_rfc3339(), numero],
                    );
                }
            }
            // Umbrales y sostenido: el nivel debe mantenerse los
            // minutos configurados antes de que el centro alerte.
            let umbrales: Vec<Value> = punto_cfg.get("umbrales")
                .and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let nivel = valor.as_f64()
                .and_then(|v| evaluar(v, &umbrales));
            let (estado, alerta_nivel, alerta_minutos) = match &nivel {
                None => {
                    if nivel_prev.is_empty() {
                        ("ok".to_string(), Value::Null, Value::Null)
                    } else {
                        let _ = bd.execute(
                            "UPDATE puntos_estado SET nivel='', nivel_desde=0 \
                             WHERE clave=?1", rusqlite::params![clave]);
                        ("ok".to_string(), Value::Null, Value::Null)
                    }
                }
                Some((nombre_nivel, minutos)) => {
                    let desde = if nivel_prev == *nombre_nivel && nivel_desde > 0 {
                        nivel_desde
                    } else {
                        let _ = bd.execute(
                            "INSERT INTO puntos_estado (clave, nivel, nivel_desde) \
                             VALUES (?1, ?2, ?3) ON CONFLICT(clave) DO UPDATE SET \
                             nivel=excluded.nivel, nivel_desde=excluded.nivel_desde",
                            rusqlite::params![clave, nombre_nivel, ahora]);
                        ahora
                    };
                    let sostenido = ahora - desde >= minutos * 60;
                    (nombre_nivel.clone(),
                     if sostenido { json!(nombre_nivel) } else { Value::Null },
                     json!(minutos))
                }
            };
            let estado_final = if error.is_some() {
                if error.as_deref().map(|e| e.starts_with("sin activar"))
                    .unwrap_or(false) {
                    "sin_activar".to_string()
                } else {
                    "error_recogida".to_string()
                }
            } else if valor.is_null() {
                "sin_dato".to_string()
            } else {
                estado
            };
            puntos.push(json!({
                "id": punto_id,
                "mostrar_lista": punto_cfg.get("mostrar_lista")
                    .and_then(|v| v.as_bool()).unwrap_or(false),
                "valor": valor,
                "estado": estado_final,
                "alerta_nivel": alerta_nivel,
                "alerta_minutos": alerta_minutos,
                "error": error,
            }));
        }
        if !puntos.is_empty() {
            salida.push(json!({
                "id": app.id,
                "aplicacion_id": aplicacion_id,
                "nombre": app.nombre,
                "puntos": puntos,
            }));
        }
    }
    // Poda del histórico: un año.
    let _ = bd.execute(
        "DELETE FROM puntos_historico WHERE fecha < ?1",
        rusqlite::params![(chrono::Utc::now()
            - chrono::Duration::days(400)).to_rfc3339()],
    );
    json!(salida)
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn umbrales_nivel_mas_grave() {
        let umbrales = vec![
            json!({"nivel": "warning", "operador": "mayor", "valor": 80, "minutos": 5}),
            json!({"nivel": "error", "operador": "mayor", "valor": 95, "minutos": 1}),
        ];
        assert_eq!(evaluar(50.0, &umbrales), None);
        assert_eq!(evaluar(90.0, &umbrales),
                   Some(("warning".to_string(), 5)));
        assert_eq!(evaluar(99.0, &umbrales),
                   Some(("error".to_string(), 1)));
        let menor = vec![
            json!({"nivel": "warning", "operador": "menor", "valor": 95, "minutos": 5}),
        ];
        assert_eq!(evaluar(90.0, &menor),
                   Some(("warning".to_string(), 5)));
        assert_eq!(evaluar(99.0, &menor), None);
    }
}
