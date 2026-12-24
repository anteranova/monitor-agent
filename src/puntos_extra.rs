// Recogida de puntos de la segunda tanda fácil: Caddy y Traefik
// (métricas Prometheus), PHP-FPM (estado JSON), PM2 y Docker (CLI
// local), Memcached (stats), Elasticsearch/OpenSearch (API HTTP) y
// Postfix (cola con postqueue). Mismo patrón que puntos_api: todo
// local, esperas cortas y errores que explican qué falta activar.
use crate::puntos_api::{http_get, mapa, numero, poner, texto};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Suma de una métrica Prometheus, opcionalmente solo las series
/// cuya etiqueta contiene un texto (p. ej. code="5..").
fn prom_suma(cuerpo: &str, metrica: &str, etiqueta: Option<&str>) -> Option<f64> {
    let mut total = 0.0;
    let mut encontrada = false;
    for linea in cuerpo.lines() {
        let linea = linea.trim();
        if linea.starts_with('#') || !linea.starts_with(metrica) { continue; }
        let resto = &linea[metrica.len()..];
        if !(resto.starts_with('{') || resto.starts_with(' ')) { continue; }
        if let Some(filtro) = etiqueta {
            if !resto.contains(filtro) { continue; }
        }
        if let Some(valor) = resto.split_whitespace().last()
            .and_then(|v| v.parse::<f64>().ok()) {
            total += valor;
            encontrada = true;
        }
    }
    encontrada.then_some(total)
}

fn prom_5xx(cuerpo: &str, metrica: &str) -> Option<f64> {
    // code="500".."599" o status="5xx" según el exportador.
    let mut total = 0.0;
    let mut encontrada = false;
    for codigo in 500..600 {
        for filtro in [format!("code=\"{codigo}\""), format!("status=\"{codigo}\"")] {
            if let Some(v) = prom_suma(cuerpo, metrica, Some(&filtro)) {
                total += v;
                encontrada = true;
            }
        }
    }
    encontrada.then_some(total)
}

fn caddy(comunes: &Value) -> Result<Value, String> {
    let url = texto(comunes, "url", "http://127.0.0.1:2019/metrics");
    let cuerpo = http_get(&url, "", "", "Caddy")?;
    let mut m = mapa();
    poner(&mut m, "peticiones_min",
          prom_suma(&cuerpo, "caddy_http_requests_total", None));
    poner(&mut m, "respuestas_5xx_min",
          prom_5xx(&cuerpo, "caddy_http_requests_total"));
    let suma = prom_suma(&cuerpo, "caddy_http_request_duration_seconds_sum", None);
    let cuenta = prom_suma(&cuerpo, "caddy_http_request_duration_seconds_count", None);
    poner(&mut m, "tiempo_respuesta", match (suma, cuenta) {
        (Some(s), Some(c)) if c > 0.0 => Some(s / c * 1000.0),
        _ => None,
    });
    poner(&mut m, "memoria_usada",
          prom_suma(&cuerpo, "process_resident_memory_bytes", None));
    if m.values().all(|v| v.is_null()) {
        return Err("sin activar: la respuesta de Caddy no trae métricas; \
                    activa las métricas (servers { metrics })".into());
    }
    Ok(Value::Object(m))
}

fn traefik(comunes: &Value) -> Result<Value, String> {
    let url = texto(comunes, "url", "http://127.0.0.1:8080/metrics");
    let cuerpo = http_get(&url, "", "", "Traefik")?;
    let mut m = mapa();
    poner(&mut m, "peticiones_min",
          prom_suma(&cuerpo, "traefik_service_requests_total", None)
              .or_else(|| prom_suma(&cuerpo, "traefik_entrypoint_requests_total", None)));
    poner(&mut m, "respuestas_5xx_min",
          prom_5xx(&cuerpo, "traefik_service_requests_total")
              .or_else(|| prom_5xx(&cuerpo, "traefik_entrypoint_requests_total")));
    let suma = prom_suma(&cuerpo, "traefik_service_request_duration_seconds_sum", None);
    let cuenta = prom_suma(&cuerpo, "traefik_service_request_duration_seconds_count", None);
    poner(&mut m, "tiempo_respuesta", match (suma, cuenta) {
        (Some(s), Some(c)) if c > 0.0 => Some(s / c * 1000.0),
        _ => None,
    });
    poner(&mut m, "memoria_usada",
          prom_suma(&cuerpo, "process_resident_memory_bytes", None));
    if m.values().all(|v| v.is_null()) {
        return Err("sin activar: la respuesta de Traefik no trae métricas; \
                    activa metrics.prometheus".into());
    }
    Ok(Value::Object(m))
}

fn php_fpm(comunes: &Value) -> Result<Value, String> {
    let url = texto(comunes, "url", "http://127.0.0.1/status?json");
    let cuerpo = http_get(&url, "", "", "PHP-FPM")?;
    let datos: Value = serde_json::from_str(&cuerpo).map_err(|_| {
        "sin activar: la respuesta de PHP-FPM no es el estado JSON; \
         comprueba pm.status_path y que la URL lleva ?json".to_string()
    })?;
    let de = |k: &str| datos.get(k).and_then(|v| v.as_f64());
    let mut m = mapa();
    poner(&mut m, "procesos_activos", de("active processes"));
    poner(&mut m, "procesos_libres", de("idle processes"));
    poner(&mut m, "cola_escucha", de("listen queue"));
    poner(&mut m, "peticiones_min", de("accepted conn"));
    poner(&mut m, "max_hijos_alcanzado_min", de("max children reached"));
    poner(&mut m, "peticiones_lentas_min", de("slow requests"));
    Ok(Value::Object(m))
}

fn pm2() -> Result<Value, String> {
    let procesos = crate::pm2::listar()
        .map_err(|e| format!("sin activar: {e}"))?;
    let en_linea: usize = procesos.iter().map(|p| p.en_linea).sum();
    let total: usize = procesos.iter().map(|p| p.instancias).sum();
    let reinicios: u64 = procesos.iter().map(|p| p.reinicios).sum();
    let cpu: f64 = procesos.iter().map(|p| p.cpu).sum();
    let memoria: f64 = procesos.iter().map(|p| p.memoria_mb).sum();
    let mut m = mapa();
    poner(&mut m, "procesos_en_linea", Some(en_linea as f64));
    poner(&mut m, "procesos_caidos", Some((total - en_linea) as f64));
    poner(&mut m, "reinicios_min", Some(reinicios as f64));
    poner(&mut m, "cpu_total", Some(cpu));
    poner(&mut m, "memoria_total", Some(memoria * 1_048_576.0));
    Ok(Value::Object(m))
}

fn docker() -> Result<Value, String> {
    let contenedores = crate::docker::listar()
        .map_err(|e| format!("sin activar: {e}"))?;
    let corriendo = contenedores.iter().filter(|c| c.corriendo()).count();
    let reiniciando = contenedores.iter()
        .filter(|c| matches!(c.estado_docker.to_lowercase().as_str(),
                             "restarting" | "paused"))
        .count();
    let mut m = mapa();
    poner(&mut m, "contenedores_corriendo", Some(corriendo as f64));
    poner(&mut m, "contenedores_parados",
          Some((contenedores.len() - corriendo - reiniciando) as f64));
    poner(&mut m, "contenedores_reiniciando", Some(reiniciando as f64));
    poner(&mut m, "contenedores_total", Some(contenedores.len() as f64));
    Ok(Value::Object(m))
}

fn memcached(comunes: &Value) -> Result<Value, String> {
    let host = texto(comunes, "host", "127.0.0.1");
    let puerto = numero(comunes, "puerto", 11211.0) as u16;
    let destino = format!("{host}:{puerto}");
    let mut flujo = TcpStream::connect(&destino).map_err(|e| format!(
        "sin activar: no se pudo conectar con Memcached en {destino} ({e})"))?;
    let _ = flujo.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = flujo.set_write_timeout(Some(Duration::from_secs(3)));
    flujo.write_all(b"stats\r\n")
        .map_err(|e| format!("no se pudo pedir stats a Memcached: {e}"))?;
    // Memcached cierra con END; se lee hasta verlo o agotar la espera.
    let mut respuesta = Vec::new();
    let mut trozo = [0u8; 8192];
    loop {
        match flujo.read(&mut trozo) {
            Ok(0) => break,
            Ok(n) => {
                respuesta.extend_from_slice(&trozo[..n]);
                if respuesta.windows(5).any(|v| v == b"\r\nEND") { break; }
                if respuesta.len() > 1024 * 1024 { break; }
            }
            Err(_) => break,
        }
    }
    let respuesta = String::from_utf8_lossy(&respuesta).to_string();
    let mut campos: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    for linea in respuesta.lines() {
        let partes: Vec<&str> = linea.split_whitespace().collect();
        if partes.len() == 3 && partes[0] == "STAT" {
            if let Ok(v) = partes[2].parse::<f64>() {
                campos.insert(partes[1].to_string(), v);
            }
        }
    }
    if campos.is_empty() {
        return Err("sin activar: Memcached no devolvió stats".into());
    }
    let de = |k: &str| campos.get(k).copied();
    let mut m = mapa();
    poner(&mut m, "conexiones", de("curr_connections"));
    poner(&mut m, "memoria_usada", de("bytes"));
    let maximo = de("limit_maxbytes").unwrap_or(0.0);
    poner(&mut m, "uso_memoria", if maximo > 0.0 {
        de("bytes").map(|b| (b / maximo * 1000.0).round() / 10.0)
    } else { None });
    let aciertos = de("get_hits").unwrap_or(0.0);
    let fallos = de("get_misses").unwrap_or(0.0);
    poner(&mut m, "aciertos_cache", if aciertos + fallos > 0.0 {
        Some((aciertos / (aciertos + fallos) * 1000.0).round() / 10.0)
    } else { None });
    poner(&mut m, "operaciones_min",
          Some(de("cmd_get").unwrap_or(0.0) + de("cmd_set").unwrap_or(0.0)));
    poner(&mut m, "expulsiones_min", de("evictions"));
    poner(&mut m, "elementos", de("curr_items"));
    Ok(Value::Object(m))
}

fn busqueda(comunes: &Value, nombre: &str) -> Result<Value, String> {
    let base = texto(comunes, "url", "http://127.0.0.1:9200");
    let base = base.trim_end_matches('/').to_string();
    let usuario = texto(comunes, "usuario", "");
    let clave = texto(comunes, "clave", "");
    let salud: Value = serde_json::from_str(&http_get(
        &format!("{base}/_cluster/health"), &usuario, &clave, nombre)?)
        .map_err(|_| format!(
            "sin activar: la respuesta de {nombre} no es su API; \
             comprueba la URL y las credenciales"))?;
    let stats: Value = serde_json::from_str(&http_get(
        &format!("{base}/_cluster/stats"), &usuario, &clave, nombre)
        .unwrap_or_default()).unwrap_or(json!({}));
    let nodos: Value = serde_json::from_str(&http_get(
        &format!("{base}/_nodes/stats/jvm"), &usuario, &clave, nombre)
        .unwrap_or_default()).unwrap_or(json!({}));
    let mut m = mapa();
    m.insert("estado_cluster".into(), salud.get("status")
        .cloned().unwrap_or(Value::Null));
    poner(&mut m, "nodos",
          salud.get("number_of_nodes").and_then(|v| v.as_f64()));
    poner(&mut m, "shards_sin_asignar",
          salud.get("unassigned_shards").and_then(|v| v.as_f64()));
    poner(&mut m, "documentos", stats.pointer("/indices/docs/count")
        .and_then(|v| v.as_f64()));
    poner(&mut m, "tamano_indices", stats.pointer("/indices/store/size_in_bytes")
        .and_then(|v| v.as_f64()));
    let heap = nodos.get("nodes").and_then(|n| n.as_object())
        .map(|nodos| nodos.values()
            .filter_map(|n| n.pointer("/jvm/mem/heap_used_percent")
                .and_then(|v| v.as_f64()))
            .fold(0.0_f64, f64::max));
    poner(&mut m, "heap_jvm", heap.filter(|h| *h > 0.0));
    Ok(Value::Object(m))
}

fn postfix() -> Result<Value, String> {
    let mut comando = std::process::Command::new("postqueue");
    comando.arg("-j");
    let (ok, salida, errores) =
        crate::ejecutar_con_limite_completo(comando, 8, 16 * 1024 * 1024)
            .map_err(|e| if e.contains("os error 2") {
                "sin activar: no se encuentra el comando postqueue; \
                 ¿está Postfix instalado en este servidor?".to_string()
            } else {
                format!("sin activar: postqueue no responde: {e}")
            })?;
    if !ok {
        let detalle = String::from_utf8_lossy(&errores);
        let primera = detalle.lines().next().unwrap_or("").trim();
        return Err(format!("sin activar: postqueue falló: {primera}"));
    }
    let (mut total, mut diferidos, mut activos) = (0.0, 0.0, 0.0);
    for linea in String::from_utf8_lossy(&salida).lines() {
        let Ok(mensaje) = serde_json::from_str::<Value>(linea) else { continue };
        total += 1.0;
        match mensaje.get("queue_name").and_then(|v| v.as_str()) {
            Some("deferred") => diferidos += 1.0,
            Some("active") => activos += 1.0,
            _ => {}
        }
    }
    let mut m = mapa();
    poner(&mut m, "mensajes_en_cola", Some(total));
    poner(&mut m, "mensajes_diferidos", Some(diferidos));
    poner(&mut m, "mensajes_activos", Some(activos));
    Ok(Value::Object(m))
}

pub fn recoger(aplicacion_id: &str, comunes: &Value)
    -> Result<Value, String>
{
    match aplicacion_id {
        "caddy" => caddy(comunes),
        "traefik" => traefik(comunes),
        "php-fpm" => php_fpm(comunes),
        "pm2" => pm2(),
        "docker" => docker(),
        "memcached" => memcached(comunes),
        "elasticsearch" => busqueda(comunes, "Elasticsearch"),
        "opensearch" => busqueda(comunes, "OpenSearch"),
        "postfix" => postfix(),
        _ => Err("sin activar: este punto aún no se recoge en el agente".into()),
    }
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn prometheus_suma_y_5xx() {
        let cuerpo = "\
# HELP caddy_http_requests_total Counter\n\
caddy_http_requests_total{code=\"200\",handler=\"file_server\"} 1000\n\
caddy_http_requests_total{code=\"404\",handler=\"file_server\"} 20\n\
caddy_http_requests_total{code=\"502\",handler=\"reverse_proxy\"} 7\n\
caddy_http_requests_total{code=\"503\",handler=\"reverse_proxy\"} 3\n\
process_resident_memory_bytes 5.2e7\n";
        assert_eq!(prom_suma(cuerpo, "caddy_http_requests_total", None),
                   Some(1030.0));
        assert_eq!(prom_5xx(cuerpo, "caddy_http_requests_total"), Some(10.0));
        assert_eq!(prom_suma(cuerpo, "process_resident_memory_bytes", None),
                   Some(5.2e7));
        assert_eq!(prom_suma(cuerpo, "no_existe", None), None);
    }
}
