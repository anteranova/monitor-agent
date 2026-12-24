// Recogida de puntos por API local: Nginx (stub_status), Apache
// (server-status), HAProxy (stats CSV), Redis (INFO) y RabbitMQ
// (API de gestión). Todo contra el propio servidor o la red local,
// con tiempos de espera cortos para no frenar el ciclo. Las
// credenciales viven solo en la configuración del agente.
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

const ESPERA: Duration = Duration::from_secs(3);

fn texto(comunes: &Value, id: &str, defecto: &str) -> String {
    comunes.get(id).and_then(|v| v.as_str())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| defecto.to_string())
}

fn numero(comunes: &Value, id: &str, defecto: f64) -> f64 {
    comunes.get(id).and_then(|v| v.as_f64()).unwrap_or(defecto)
}

/// GET HTTP sencillo (solo http://, pensado para endpoints locales).
/// Devuelve el cuerpo; los errores explican qué falta activar.
fn http_get(url: &str, usuario: &str, clave: &str,
            que: &str) -> Result<String, String> {
    let resto = url.strip_prefix("http://").ok_or_else(|| format!(
        "sin activar: la URL de {que} debe ser http:// (endpoint local)"))?;
    let (autoridad, ruta) = match resto.find('/') {
        Some(i) => (&resto[..i], &resto[i..]),
        None => (resto, "/"),
    };
    let destino = if autoridad.contains(':') {
        autoridad.to_string()
    } else {
        format!("{autoridad}:80")
    };
    let mut flujo = TcpStream::connect(&destino).map_err(|e| format!(
        "sin activar: no se pudo conectar con {que} en {url} ({e}). \
         Comprueba que el endpoint de estado está activado y la URL es correcta"))?;
    let _ = flujo.set_read_timeout(Some(ESPERA));
    let _ = flujo.set_write_timeout(Some(ESPERA));
    let mut peticion = format!(
        "GET {ruta} HTTP/1.0\r\nHost: {autoridad}\r\n\
         User-Agent: Farant\r\nAccept: */*\r\n");
    if !usuario.is_empty() {
        use base64::Engine;
        let credenciales = base64::engine::general_purpose::STANDARD
            .encode(format!("{usuario}:{clave}"));
        peticion.push_str(&format!("Authorization: Basic {credenciales}\r\n"));
    }
    peticion.push_str("\r\n");
    flujo.write_all(peticion.as_bytes()).map_err(|e| format!(
        "no se pudo pedir el estado a {que}: {e}"))?;
    let mut respuesta = Vec::new();
    flujo.take(2 * 1024 * 1024).read_to_end(&mut respuesta)
        .map_err(|e| format!("no se pudo leer la respuesta de {que}: {e}"))?;
    let respuesta = String::from_utf8_lossy(&respuesta).to_string();
    let (cabeceras, cuerpo) = respuesta.split_once("\r\n\r\n")
        .ok_or_else(|| format!("respuesta inesperada de {que}"))?;
    let estado = cabeceras.lines().next().unwrap_or("");
    if !estado.contains(" 200") {
        return Err(format!(
            "sin activar: {que} respondió «{estado}» en {url}. \
             Comprueba que el endpoint de estado está activado y, si pide \
             usuario, que las credenciales son correctas"));
    }
    Ok(cuerpo.to_string())
}

fn mapa() -> Map<String, Value> {
    Map::new()
}

fn poner(m: &mut Map<String, Value>, id: &str, valor: Option<f64>) {
    m.insert(id.to_string(),
             valor.map(|v| json!(v)).unwrap_or(Value::Null));
}

/// Nginx stub_status:
/// Active connections: 291
/// server accepts handled requests
///  16630948 16630948 31070465
/// Reading: 6 Writing: 179 Waiting: 106
fn nginx(comunes: &Value) -> Result<Value, String> {
    let url = texto(comunes, "url", "http://127.0.0.1/nginx_status");
    let cuerpo = http_get(&url, "", "", "Nginx")?;
    let mut m = mapa();
    let mut numeros_contadores: Vec<f64> = Vec::new();
    for linea in cuerpo.lines() {
        let linea = linea.trim();
        if let Some(v) = linea.strip_prefix("Active connections:") {
            poner(&mut m, "conexiones_activas", v.trim().parse().ok());
        } else if linea.starts_with("Reading:") {
            for trozo in linea.split_whitespace() {
                // Reading: 6 Writing: 179 Waiting: 106
                let _ = trozo;
            }
            let partes: Vec<&str> = linea.split_whitespace().collect();
            for (i, parte) in partes.iter().enumerate() {
                let valor = partes.get(i + 1)
                    .and_then(|v| v.parse::<f64>().ok());
                match *parte {
                    "Reading:" => poner(&mut m, "leyendo", valor),
                    "Writing:" => poner(&mut m, "escribiendo", valor),
                    "Waiting:" => poner(&mut m, "esperando", valor),
                    _ => {}
                }
            }
        } else {
            let nums: Vec<f64> = linea.split_whitespace()
                .filter_map(|t| t.parse::<f64>().ok()).collect();
            if nums.len() == 3 {
                numeros_contadores = nums;
            }
        }
    }
    if numeros_contadores.len() == 3 {
        let (aceptadas, atendidas, peticiones) =
            (numeros_contadores[0], numeros_contadores[1], numeros_contadores[2]);
        poner(&mut m, "peticiones_min", Some(peticiones));
        poner(&mut m, "conexiones_perdidas_min",
              Some((aceptadas - atendidas).max(0.0)));
    }
    if m.is_empty() {
        return Err("sin activar: la respuesta de Nginx no parece \
                    stub_status; comprueba la URL de estado".into());
    }
    Ok(Value::Object(m))
}

/// Apache server-status?auto: líneas Clave: valor.
fn apache(comunes: &Value) -> Result<Value, String> {
    let url = texto(comunes, "url", "http://127.0.0.1/server-status?auto");
    let usuario = texto(comunes, "usuario", "");
    let clave = texto(comunes, "clave", "");
    let cuerpo = http_get(&url, &usuario, &clave, "Apache")?;
    let mut m = mapa();
    for linea in cuerpo.lines() {
        let Some((clave_linea, valor)) = linea.split_once(':') else { continue };
        let valor: Option<f64> = valor.trim().parse().ok();
        match clave_linea.trim() {
            "BusyWorkers" => poner(&mut m, "trabajadores_ocupados", valor),
            "IdleWorkers" => poner(&mut m, "trabajadores_libres", valor),
            "Total Accesses" => poner(&mut m, "peticiones_min", valor),
            "Total kBytes" => poner(&mut m, "trafico_min",
                                    valor.map(|kb| kb * 1024.0)),
            _ => {}
        }
    }
    if m.is_empty() {
        return Err("sin activar: la respuesta de Apache no parece \
                    server-status; comprueba la URL de estado".into());
    }
    Ok(Value::Object(m))
}

/// HAProxy stats CSV: una fila por frontend/backend/servidor.
fn haproxy(comunes: &Value) -> Result<Value, String> {
    let url = texto(comunes, "url", "http://127.0.0.1:8404/stats;csv");
    let usuario = texto(comunes, "usuario", "");
    let clave = texto(comunes, "clave", "");
    let cuerpo = http_get(&url, &usuario, &clave, "HAProxy")?;
    let mut sesiones = 0.0;
    let mut cola = 0.0;
    let mut caidos = 0.0;
    let mut cinco_xx = 0.0;
    let mut errores_conexion = 0.0;
    let mut tiempos: Vec<f64> = Vec::new();
    let mut filas = 0;
    for linea in cuerpo.lines() {
        let linea = linea.trim().trim_start_matches('#').trim();
        if linea.is_empty() || linea.starts_with("pxname") { continue; }
        let campos: Vec<&str> = linea.split(',').collect();
        if campos.len() < 50 { continue; }
        filas += 1;
        let svname = campos[1];
        let num = |i: usize| campos.get(i)
            .and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.0);
        if svname == "BACKEND" {
            cola += num(2);          // qcur
            sesiones += num(4);      // scur
            errores_conexion += num(13); // econ
            cinco_xx += num(41);     // hrsp_5xx
            let rtime = num(59); // rtime
            if rtime > 0.0 { tiempos.push(rtime); }
        } else if svname != "FRONTEND" {
            let estado = campos.get(17).map(|v| v.trim()).unwrap_or("");
            if estado.starts_with("DOWN") { caidos += 1.0; }
        }
    }
    if filas == 0 {
        return Err("sin activar: la respuesta de HAProxy no parece el \
                    CSV de estadísticas; comprueba la URL (debe acabar \
                    en ;csv)".into());
    }
    let mut m = mapa();
    poner(&mut m, "sesiones_actuales", Some(sesiones));
    poner(&mut m, "cola_actual", Some(cola));
    poner(&mut m, "servidores_caidos", Some(caidos));
    poner(&mut m, "respuestas_5xx_min", Some(cinco_xx));
    poner(&mut m, "errores_conexion_min", Some(errores_conexion));
    poner(&mut m, "tiempo_respuesta", if tiempos.is_empty() {
        None
    } else {
        Some(tiempos.iter().sum::<f64>() / tiempos.len() as f64)
    });
    Ok(Value::Object(m))
}

/// Redis INFO por el protocolo RESP.
fn redis(comunes: &Value) -> Result<Value, String> {
    let host = texto(comunes, "host", "127.0.0.1");
    let puerto = numero(comunes, "puerto", 6379.0) as u16;
    let clave = texto(comunes, "clave", "");
    let destino = format!("{host}:{puerto}");
    let mut flujo = TcpStream::connect(&destino).map_err(|e| format!(
        "sin activar: no se pudo conectar con Redis en {destino} ({e})"))?;
    let _ = flujo.set_read_timeout(Some(ESPERA));
    let _ = flujo.set_write_timeout(Some(ESPERA));
    let mut comando = String::new();
    if !clave.is_empty() {
        comando.push_str(&format!(
            "*2\r\n$4\r\nAUTH\r\n${}\r\n{clave}\r\n", clave.len()));
    }
    comando.push_str("*1\r\n$4\r\nINFO\r\n");
    flujo.write_all(comando.as_bytes())
        .map_err(|e| format!("no se pudo pedir INFO a Redis: {e}"))?;
    let mut respuesta = Vec::new();
    flujo.take(1024 * 1024).read_to_end(&mut respuesta)
        .map_err(|e| format!("no se pudo leer la respuesta de Redis: {e}"))?;
    let respuesta = String::from_utf8_lossy(&respuesta).to_string();
    if respuesta.contains("NOAUTH") || respuesta.contains("WRONGPASS")
        || respuesta.contains("-ERR") {
        return Err("sin activar: Redis rechazó la autenticación; \
                    comprueba la contraseña".into());
    }
    let mut campos: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for linea in respuesta.lines() {
        if let Some((k, v)) = linea.split_once(':') {
            campos.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    if campos.is_empty() {
        return Err("sin activar: Redis no devolvió INFO".into());
    }
    let num = |k: &str| campos.get(k)
        .and_then(|v| v.parse::<f64>().ok());
    let mut m = mapa();
    poner(&mut m, "clientes_conectados", num("connected_clients"));
    poner(&mut m, "memoria_usada", num("used_memory"));
    let maximo = num("maxmemory").unwrap_or(0.0);
    poner(&mut m, "uso_memoria", if maximo > 0.0 {
        num("used_memory").map(|u| (u / maximo * 1000.0).round() / 10.0)
    } else {
        None
    });
    poner(&mut m, "operaciones_seg", num("instantaneous_ops_per_sec"));
    let aciertos = num("keyspace_hits").unwrap_or(0.0);
    let fallos = num("keyspace_misses").unwrap_or(0.0);
    poner(&mut m, "aciertos_cache", if aciertos + fallos > 0.0 {
        Some((aciertos / (aciertos + fallos) * 1000.0).round() / 10.0)
    } else {
        None
    });
    poner(&mut m, "claves_expiradas_min", num("expired_keys"));
    poner(&mut m, "conexiones_rechazadas_min", num("rejected_connections"));
    poner(&mut m, "replicas_conectadas", num("connected_slaves"));
    m.insert("rol".into(), campos.get("role")
        .map(|r| json!(if r == "master" { "principal" } else { "réplica" }))
        .unwrap_or(Value::Null));
    Ok(Value::Object(m))
}

/// RabbitMQ: API de gestión (overview + queues + nodes).
fn rabbitmq(comunes: &Value) -> Result<Value, String> {
    let base = texto(comunes, "url", "http://127.0.0.1:15672");
    let base = base.trim_end_matches('/').to_string();
    let usuario = texto(comunes, "usuario", "guest");
    let clave = texto(comunes, "clave", "guest");
    let overview: Value = serde_json::from_str(&http_get(
        &format!("{base}/api/overview"), &usuario, &clave, "RabbitMQ")?)
        .map_err(|_| "sin activar: la respuesta de RabbitMQ no es la \
                       API de gestión; comprueba la URL y que el plugin \
                       rabbitmq_management está activado".to_string())?;
    let colas: Value = serde_json::from_str(&http_get(
        &format!("{base}/api/queues"), &usuario, &clave, "RabbitMQ")?)
        .unwrap_or(json!([]));
    let nodos: Value = serde_json::from_str(&http_get(
        &format!("{base}/api/nodes"), &usuario, &clave, "RabbitMQ")?)
        .unwrap_or(json!([]));
    let mut m = mapa();
    let totales = overview.get("object_totals");
    let de = |v: Option<&Value>, k: &str| v
        .and_then(|o| o.get(k)).and_then(|x| x.as_f64());
    poner(&mut m, "conexiones", de(totales, "connections"));
    poner(&mut m, "canales", de(totales, "channels"));
    let (mut en_cola, mut sin_confirmar, mut consumidores) = (0.0, 0.0, 0.0);
    if let Some(lista) = colas.as_array() {
        for cola in lista {
            en_cola += cola.get("messages_ready")
                .and_then(|v| v.as_f64()).unwrap_or(0.0);
            sin_confirmar += cola.get("messages_unacknowledged")
                .and_then(|v| v.as_f64()).unwrap_or(0.0);
            consumidores += cola.get("consumers")
                .and_then(|v| v.as_f64()).unwrap_or(0.0);
        }
    }
    poner(&mut m, "mensajes_en_cola", Some(en_cola));
    poner(&mut m, "mensajes_sin_confirmar", Some(sin_confirmar));
    poner(&mut m, "consumidores", Some(consumidores));
    let stats = overview.get("message_stats");
    let tasa = |k: &str| stats
        .and_then(|s| s.get(format!("{k}_details")))
        .and_then(|d| d.get("rate")).and_then(|v| v.as_f64());
    poner(&mut m, "publicacion_seg", tasa("publish"));
    poner(&mut m, "entrega_seg", tasa("deliver_get"));
    let nodo = nodos.as_array().and_then(|l| l.first());
    poner(&mut m, "memoria_nodo", de(nodo, "mem_used"));
    let alarma = |k: &str| nodo
        .and_then(|n| n.get(k)).and_then(|v| v.as_bool())
        .map(|b| if b { 1.0 } else { 0.0 });
    poner(&mut m, "alarma_memoria", alarma("mem_alarm"));
    poner(&mut m, "alarma_disco", alarma("disk_free_alarm"));
    Ok(Value::Object(m))
}

/// Recoge todos los puntos API de una aplicación de una vez.
pub fn recoger(aplicacion_id: &str, comunes: &Value)
    -> Result<Value, String>
{
    match aplicacion_id {
        "nginx" => nginx(comunes),
        "apache" => apache(comunes),
        "haproxy" => haproxy(comunes),
        "redis" => redis(comunes),
        "rabbitmq" => rabbitmq(comunes),
        _ => Err("sin activar: este punto aún no se recoge en el agente".into()),
    }
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn nginx_parsea_stub_status() {
        // Sin servidor real: se prueba el parseo con un TcpListener.
        let escucha = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let puerto = escucha.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut flujo, _) = escucha.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = flujo.read(&mut buf);
            let cuerpo = "Active connections: 291 \n\
                server accepts handled requests\n\
                 16630948 16630940 31070465 \n\
                Reading: 6 Writing: 179 Waiting: 106 \n";
            let _ = flujo.write_all(format!(
                "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{cuerpo}",
                cuerpo.len()).as_bytes());
        });
        let comunes = json!({"url": format!("http://127.0.0.1:{puerto}/nginx_status")});
        let r = nginx(&comunes).unwrap();
        assert_eq!(r["conexiones_activas"], json!(291.0));
        assert_eq!(r["peticiones_min"], json!(31070465.0));
        assert_eq!(r["conexiones_perdidas_min"], json!(8.0));
        assert_eq!(r["esperando"], json!(106.0));
    }

    #[test]
    fn haproxy_suma_backends_y_caidos() {
        let escucha = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let puerto = escucha.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut flujo, _) = escucha.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = flujo.read(&mut buf);
            let fila = |sv: &str, estado: &str| {
                let mut c = vec!["0"; 62];
                c[0] = "web"; c[1] = sv; c[2] = "3"; c[4] = "40";
                c[13] = "2"; c[17] = estado; c[41] = "5"; c[59] = "120";
                c.join(",")
            };
            let cuerpo = format!("# pxname,svname\n{}\n{}\n{}\n",
                fila("BACKEND", "UP"), fila("srv1", "UP"),
                fila("srv2", "DOWN"));
            let _ = flujo.write_all(format!(
                "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{cuerpo}",
                cuerpo.len()).as_bytes());
        });
        let comunes = json!({"url": format!("http://127.0.0.1:{puerto}/stats;csv")});
        let r = haproxy(&comunes).unwrap();
        assert_eq!(r["sesiones_actuales"], json!(40.0));
        assert_eq!(r["cola_actual"], json!(3.0));
        assert_eq!(r["servidores_caidos"], json!(1.0));
        assert_eq!(r["respuestas_5xx_min"], json!(5.0));
        assert_eq!(r["tiempo_respuesta"], json!(120.0));
    }
}
