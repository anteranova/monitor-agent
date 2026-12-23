// Herramientas de diagnóstico que ejecuta el agente desde el
// servidor del cliente: ping, llamada a webservice, diagnóstico
// HTTPS, telnet (conexión TCP) y puertos en escucha en la propia
// máquina. La configuración es un JSON único
//   {"tipo": "ping"|"webservice"|"https"|"telnet"|"puertos",
//    "destino": "...",
//    "opciones": {...}}
// que llega por task manual o se guarda tal cual en la tabla
// herramientas_programadas de este SQLite (ver comprobaciones.rs)
// para ejecutarse de forma periódica sin tasks entre Farant y el
// agente: la ejecución (ejecutar) es la misma en ambos casos.

use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ejecuta la herramienta descrita por la configuración y devuelve
/// el resultado completo. Nunca entra en pánico: los fallos van en
/// el propio JSON (ok=false y error, o avisos).
pub async fn ejecutar(config: &Value) -> Value {
    let tipo = config.get("tipo").and_then(|v| v.as_str()).unwrap_or("");
    let destino = config.get("destino").and_then(|v| v.as_str())
        .unwrap_or("").trim().to_string();
    let opciones = config.get("opciones").cloned().unwrap_or_else(|| json!({}));
    let inicio = Instant::now();
    let mut resultado = match tipo {
        "ping" => ping(&destino, &opciones).await,
        "webservice" => webservice(&destino, &opciones).await,
        "https" => https(&destino, &opciones).await,
        "telnet" => telnet(&destino, &opciones).await,
        "puertos" => puertos(&destino, &opciones),
        _ => json!({"ok": false, "error": "tipo de herramienta no válido"}),
    };
    if let Some(obj) = resultado.as_object_mut() {
        obj.insert("tipo".into(), json!(tipo));
        obj.insert("destino".into(), json!(destino));
        obj.insert("duracion_ms".into(),
                   json!(inicio.elapsed().as_millis() as u64));
        obj.insert("ejecutado_en".into(),
                   json!(chrono::Utc::now().to_rfc3339()));
    }
    resultado
}

fn opt_u64(opciones: &Value, clave: &str, defecto: u64, min: u64, max: u64) -> u64 {
    opciones.get(clave).and_then(|v| v.as_u64())
        .unwrap_or(defecto).clamp(min, max)
}

fn opt_bool(opciones: &Value, clave: &str, defecto: bool) -> bool {
    opciones.get(clave).and_then(|v| v.as_bool()).unwrap_or(defecto)
}

fn opt_texto(opciones: &Value, clave: &str) -> String {
    opciones.get(clave).and_then(|v| v.as_str())
        .unwrap_or("").trim().to_string()
}

/// Host válido para ping/https: nombre o IP, sin espacios ni
/// caracteres de shell. Nunca empieza por '-' (sería una opción
/// del comando ping).
fn host_valido(host: &str) -> bool {
    !host.is_empty() && host.len() <= 253 && !host.starts_with('-')
        && host.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
}

/// Resuelve el host midiendo el tiempo de DNS. Devuelve las IP y
/// los milisegundos (0 si ya era una IP literal).
async fn resolver(host: &str, puerto: u16) -> Result<(Vec<IpAddr>, u64), String> {
    let limpio = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = limpio.parse::<IpAddr>() {
        return Ok((vec![ip], 0));
    }
    let inicio = Instant::now();
    let addrs: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::lookup_host((limpio, puerto)),
    ).await.map_err(|_| "la resolución DNS tardó demasiado".to_string())?
        .map_err(|e| format!("no se pudo resolver {host}: {e}"))?
        .collect();
    let mut ips: Vec<IpAddr> = Vec::new();
    for a in addrs {
        if !ips.contains(&a.ip()) { ips.push(a.ip()); }
    }
    if ips.is_empty() {
        return Err(format!("{host} no resolvió a ninguna IP"));
    }
    Ok((ips, inicio.elapsed().as_millis() as u64))
}

fn ips_json(ips: &[IpAddr]) -> Value {
    json!(ips.iter().map(|ip| json!({
        "ip": ip.to_string(),
        "familia": if ip.is_ipv4() { "IPv4" } else { "IPv6" },
    })).collect::<Vec<_>>())
}

// ===== Ping =====

async fn ping(destino: &str, opciones: &Value) -> Value {
    let host = destino.trim().trim_matches(|c| c == '[' || c == ']').to_string();
    if !host_valido(&host) {
        return json!({"ok": false,
            "error": "escribe un host o una IP válidos, sin espacios"});
    }
    let paquetes = opt_u64(opciones, "paquetes", 4, 1, 10);
    let espera_ms = opt_u64(opciones, "espera_ms", 2000, 200, 3000);
    let tamano = opt_u64(opciones, "tamano", 32, 0, 1472);
    let familia = opt_texto(opciones, "familia"); // "", "4" o "6"

    let (ips, dns_ms) = match resolver(&host, 0).await {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "error": e}),
    };

    // Ping real con el comando del sistema (ICMP): el agente corre
    // como administrador/root, así que tiene permiso. Argumentos
    // directos, sin shell.
    let mut cmd = tokio::process::Command::new("ping");
    #[cfg(windows)]
    {
        cmd.args(["-n", &paquetes.to_string(),
                  "-w", &espera_ms.to_string(),
                  "-l", &tamano.to_string()]);
        if familia == "4" || familia == "6" { cmd.arg(format!("-{familia}")); }
    }
    #[cfg(not(windows))]
    {
        let espera_s = ((espera_ms + 999) / 1000).max(1).to_string();
        cmd.args(["-c", &paquetes.to_string(),
                  "-W", &espera_s,
                  "-s", &tamano.to_string()]);
        if familia == "4" || familia == "6" { cmd.arg(format!("-{familia}")); }
    }
    cmd.arg(&host);
    // Si el timeout cancela, el proceso ping muere con él.
    cmd.kill_on_drop(true);
    let limite = Duration::from_millis(paquetes * (espera_ms + 1000) + 5000);
    let salida = match tokio::time::timeout(limite, cmd.output()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound =>
            return json!({"ok": false,
            "error": "ping no está instalado en este servidor (falta el comando ping). En Debian/Ubuntu se instala con: apt install iputils-ping; en RHEL/Fedora: dnf install iputils.",
            "ips": ips_json(&ips), "dns_ms": dns_ms}),
        Ok(Err(e)) => return json!({"ok": false,
            "error": format!("no se pudo ejecutar ping en este servidor: {e}"),
            "ips": ips_json(&ips), "dns_ms": dns_ms}),
        Err(_) => return json!({"ok": false,
            "error": "el ping tardó demasiado y se canceló",
            "ips": ips_json(&ips), "dns_ms": dns_ms}),
    };
    let texto = String::from_utf8_lossy(&salida.stdout).to_string();
    let texto_err = String::from_utf8_lossy(&salida.stderr).to_string();
    let respuestas = analizar_ping(&texto);
    let recibidos = respuestas.len() as u64;
    let perdidos = paquetes.saturating_sub(recibidos);
    let tiempos: Vec<f64> = respuestas.iter()
        .filter_map(|r| r["ms"].as_f64()).collect();
    let (min, media, max) = if tiempos.is_empty() {
        (Value::Null, Value::Null, Value::Null)
    } else {
        let min = tiempos.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = tiempos.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let media = tiempos.iter().sum::<f64>() / tiempos.len() as f64;
        (json!(redondear(min)), json!(redondear(media)), json!(redondear(max)))
    };
    let mut avisos = Vec::new();
    if recibidos == 0 {
        avisos.push("Sin respuesta: el host no contesta a ping o un cortafuegos bloquea ICMP.".to_string());
    } else if perdidos > 0 {
        avisos.push(format!("Pérdida de paquetes: {perdidos} de {paquetes} sin respuesta."));
    }
    if let Some(m) = media.as_f64() {
        if m > 150.0 { avisos.push(format!("Latencia alta: {m:.0} ms de media.")); }
    }
    json!({
        "ok": recibidos > 0,
        "resumen": if recibidos > 0 {
            format!("{recibidos}/{paquetes} respuestas, media {} ms",
                    media.as_f64().map(|m| format!("{m:.1}")).unwrap_or_default())
        } else { "Sin respuesta".to_string() },
        "ips": ips_json(&ips),
        "dns_ms": dns_ms,
        "enviados": paquetes,
        "recibidos": recibidos,
        "perdidos": perdidos,
        "perdida_pct": if paquetes > 0 { perdidos * 100 / paquetes } else { 0 },
        "min_ms": min, "media_ms": media, "max_ms": max,
        "respuestas": respuestas,
        "avisos": avisos,
        "salida": recortar(&format!("{texto}{texto_err}"), 4000),
    })
}

fn redondear(v: f64) -> f64 { (v * 10.0).round() / 10.0 }

/// Extrae cada respuesta de la salida de ping (Linux y Windows).
fn analizar_ping(texto: &str) -> Vec<Value> {
    let mut respuestas = Vec::new();
    for linea in texto.lines() {
        let baja = linea.to_lowercase();
        if !baja.contains("time=") && !baja.contains("time<")
            && !baja.contains("tiempo=") && !baja.contains("tiempo<") {
            continue;
        }
        // time=12.3 ms / time<1ms / tiempo=12ms
        let ms = ["time=", "time<", "tiempo=", "tiempo<"].iter()
            .find_map(|marca| baja.find(marca).map(|i| i + marca.len()))
            .and_then(|i| {
                let resto: String = baja[i..].chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
                    .collect();
                resto.replace(',', ".").parse::<f64>().ok()
            });
        let ttl = ["ttl=", "ttl "].iter()
            .find_map(|marca| baja.find(marca).map(|i| i + marca.len()))
            .and_then(|i| {
                let resto: String = baja[i..].chars()
                    .take_while(|c| c.is_ascii_digit()).collect();
                resto.parse::<u64>().ok()
            });
        let bytes = baja.split_whitespace().next()
            .and_then(|t| t.parse::<u64>().ok());
        respuestas.push(json!({
            "n": respuestas.len() + 1,
            "ms": ms.map(redondear),
            "ttl": ttl,
            "bytes": bytes,
        }));
    }
    respuestas
}

// ===== Webservice =====

async fn webservice(destino: &str, opciones: &Value) -> Value {
    let url = destino.trim().to_string();
    let parsed = match reqwest::Url::parse(&url) {
        Ok(u) if u.scheme() == "http" || u.scheme() == "https" => u,
        _ => return json!({"ok": false,
            "error": "escribe una URL completa http:// o https://"}),
    };
    let metodo = opt_texto(opciones, "metodo").to_uppercase();
    let metodo = if ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"]
        .contains(&metodo.as_str()) { metodo } else { "GET".to_string() };
    let timeout_s = opt_u64(opciones, "timeout_s", 15, 1, 30);
    let seguir = opt_bool(opciones, "seguir_redirecciones", true);
    let verificar = opt_bool(opciones, "verificar_certificado", true);
    let codigo_esperado = opt_u64(opciones, "codigo_esperado", 0, 0, 599);
    let texto_esperado = opt_texto(opciones, "texto_esperado");
    let cuerpo = opciones.get("cuerpo").and_then(|v| v.as_str())
        .unwrap_or("").to_string();
    if cuerpo.len() > 65536 {
        return json!({"ok": false, "error": "el cuerpo es demasiado grande (máx. 64 KB)"});
    }
    // Cabeceras "Nombre: valor" por línea.
    let mut cabeceras = reqwest::header::HeaderMap::new();
    for linea in opt_texto(opciones, "cabeceras").lines() {
        let linea = linea.trim();
        if linea.is_empty() { continue; }
        let Some((nombre, valor)) = linea.split_once(':') else {
            return json!({"ok": false,
                "error": format!("cabecera no válida: {linea}")});
        };
        let nombre = reqwest::header::HeaderName::from_bytes(
            nombre.trim().as_bytes());
        let valor = reqwest::header::HeaderValue::from_str(valor.trim());
        match (nombre, valor) {
            (Ok(n), Ok(v)) => { cabeceras.insert(n, v); }
            _ => return json!({"ok": false,
                "error": format!("cabecera no válida: {linea}")}),
        }
    }

    // DNS y conexión TCP de prueba, para separar dónde se pierde
    // el tiempo.
    let host = parsed.host_str().unwrap_or("").to_string();
    let puerto = parsed.port_or_known_default().unwrap_or(80);
    let (ips, dns_ms) = match resolver(&host, puerto).await {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "error": e}),
    };
    // Se prueba cada IP resuelta (máx. 4), como en telnet: si la
    // primera está caída (p. ej. IPv6 roto) pero otra responde, la
    // llamada va a la que responde, fijándola con resolve().
    let tcp_inicio = Instant::now();
    let mut ip_elegida: Option<IpAddr> = None;
    let mut intentos_tcp = Vec::new();
    for ip in ips.iter().take(4) {
        let intento = tokio::time::timeout(Duration::from_secs(5),
            tokio::net::TcpStream::connect(SocketAddr::new(*ip, puerto))).await;
        match intento {
            Ok(Ok(_)) => {
                intentos_tcp.push(json!({"ip": ip.to_string(), "ok": true}));
                ip_elegida = Some(*ip);
                break;
            }
            _ => intentos_tcp.push(json!({"ip": ip.to_string(), "ok": false})),
        }
    }
    let tcp_ms = tcp_inicio.elapsed().as_millis() as u64;
    let Some(ip_elegida) = ip_elegida else {
        return json!({"ok": false,
            "error": format!("no se pudo conectar por TCP a {host}:{puerto} en ninguna de las IP resueltas"),
            "ips": ips_json(&ips), "dns_ms": dns_ms, "tcp_ms": tcp_ms,
            "intentos": intentos_tcp});
    };

    // Cadena manual de redirecciones para poder mostrarla. El
    // método, el cuerpo y las cabeceras evolucionan con cada salto
    // como manda HTTP: 301/302/303 convierten POST en GET sin
    // cuerpo, y las cabeceras sensibles (Authorization, Cookie,
    // claves API…) no viajan a otro host ni bajan de https a http.
    let mut actual = parsed.clone();
    let mut metodo_actual = metodo.clone();
    let mut cuerpo_actual = cuerpo.clone();
    let mut cabeceras_actuales = cabeceras.clone();
    let mut cadena = Vec::new();
    let mut respuesta_final = None;
    for salto in 0..=10 {
        let inicio = Instant::now();
        // Cliente por salto para fijar la IP que respondió solo en
        // el host inicial (con el puerto de este salto).
        let mut constructor = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_s))
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(!verificar)
            .user_agent("Farant/1.0 (monitorizacion)");
        if actual.host_str() == Some(host.as_str())
            && host.parse::<IpAddr>().is_err() {
            constructor = constructor.resolve(&host, SocketAddr::new(
                ip_elegida,
                actual.port_or_known_default().unwrap_or(puerto)));
        }
        let cliente = match constructor.build() {
            Ok(c) => c,
            Err(e) => return json!({"ok": false, "error": format!("{e}: {:?}", std::error::Error::source(&e))}),
        };
        let mut peticion = cliente.request(
            reqwest::Method::from_bytes(metodo_actual.as_bytes()).unwrap(),
            actual.clone()).headers(cabeceras_actuales.clone());
        if !cuerpo_actual.is_empty()
            && metodo_actual != "GET" && metodo_actual != "HEAD" {
            peticion = peticion.body(cuerpo_actual.clone());
        }
        let resp = match peticion.send().await {
            Ok(r) => r,
            Err(e) => {
                return json!({"ok": false,
                    "error": error_reqwest(&e),
                    "ips": ips_json(&ips), "dns_ms": dns_ms,
                    "tcp_ms": tcp_ms, "cadena": cadena});
            }
        };
        let ms = inicio.elapsed().as_millis() as u64;
        let estado = resp.status();
        let ubicacion = resp.headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        cadena.push(json!({
            "url": actual.to_string(),
            "metodo": metodo_actual,
            "codigo": estado.as_u16(),
            "ms": ms,
            "ubicacion": ubicacion,
        }));
        if seguir && estado.is_redirection() {
            if let Some(loc) = &ubicacion {
                if salto == 10 {
                    return json!({"ok": false,
                        "error": "demasiadas redirecciones (más de 10)",
                        "cadena": cadena, "ips": ips_json(&ips),
                        "dns_ms": dns_ms, "tcp_ms": tcp_ms});
                }
                match actual.join(loc) {
                    Ok(siguiente)
                        if siguiente.scheme() == "http"
                            || siguiente.scheme() == "https" => {
                        let cambia_host =
                            siguiente.host_str() != actual.host_str();
                        let baja_a_http = actual.scheme() == "https"
                            && siguiente.scheme() == "http";
                        if cambia_host || baja_a_http {
                            cabeceras_actuales.retain(|nombre, _|
                                !cabecera_sensible(nombre.as_str()));
                        }
                        if cambia_host {
                            cabeceras_actuales
                                .remove(reqwest::header::HOST);
                        }
                        let (nuevo_metodo, sin_cuerpo) =
                            metodo_tras_redireccion(
                                estado.as_u16(), &metodo_actual);
                        metodo_actual = nuevo_metodo;
                        if sin_cuerpo {
                            cuerpo_actual.clear();
                            cabeceras_actuales
                                .remove(reqwest::header::CONTENT_TYPE);
                            cabeceras_actuales
                                .remove(reqwest::header::CONTENT_LENGTH);
                        }
                        actual = siguiente;
                        continue;
                    }
                    _ => return json!({"ok": false,
                        "error": format!("redirección no válida: {loc}"),
                        "cadena": cadena}),
                }
            }
        }
        respuesta_final = Some(resp);
        break;
    }
    let resp = respuesta_final.expect("siempre hay respuesta o retorno");
    let codigo = resp.status().as_u16();
    let cabeceras_resp: Vec<Value> = resp.headers().iter().map(|(n, v)| json!({
        "nombre": n.as_str(),
        "valor": v.to_str().unwrap_or("(binario)"),
    })).collect();
    let tipo_contenido = resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    // Cuerpo con tope: se lee en trozos hasta 64 KB.
    let mut bytes: Vec<u8> = Vec::new();
    let mut resp = resp;
    loop {
        match resp.chunk().await {
            Ok(Some(trozo)) => {
                bytes.extend_from_slice(&trozo);
                if bytes.len() >= 65536 { break; }
            }
            _ => break,
        }
    }
    let tamano = bytes.len();
    let texto_cuerpo = String::from_utf8_lossy(&bytes).to_string();
    let codigo_ok = if codigo_esperado > 0 {
        codigo as u64 == codigo_esperado
    } else {
        (200..300).contains(&codigo)
    };
    let texto_ok = texto_esperado.is_empty()
        || texto_cuerpo.contains(&texto_esperado);
    let mut avisos = Vec::new();
    if !codigo_ok {
        avisos.push(if codigo_esperado > 0 {
            format!("Código {codigo}, se esperaba {codigo_esperado}.")
        } else {
            format!("Código {codigo}, fuera del rango 2xx.")
        });
    }
    if !texto_ok {
        avisos.push(format!("La respuesta no contiene «{texto_esperado}»."));
    }
    if parsed.scheme() == "http" {
        avisos.push("La llamada va sin cifrar (http).".to_string());
    }
    if !verificar {
        avisos.push("No se ha verificado el certificado TLS.".to_string());
    }
    json!({
        "ok": codigo_ok && texto_ok,
        "resumen": format!("{metodo} → {codigo} en {} ms",
            cadena.last().and_then(|c| c["ms"].as_u64()).unwrap_or(0)),
        "url_final": actual.to_string(),
        "metodo_final": metodo_actual,
        "ip_conectada": ip_elegida.to_string(),
        "intentos": intentos_tcp,
        "codigo": codigo,
        "codigo_ok": codigo_ok,
        "texto_ok": texto_ok,
        "ips": ips_json(&ips),
        "dns_ms": dns_ms,
        "tcp_ms": tcp_ms,
        "cadena": cadena,
        "cabeceras": cabeceras_resp,
        "tipo_contenido": tipo_contenido,
        "tamano_bytes": tamano,
        "cuerpo": recortar(&texto_cuerpo, 4000),
        "avisos": avisos,
    })
}

/// Cabecera que no debe reenviarse a otro host en una redirección:
/// credenciales y claves. Authorization/Cookie son las clásicas;
/// también cualquier nombre con token/secret/password o acabado en
/// -key (x-api-key y similares).
fn cabecera_sensible(nombre: &str) -> bool {
    let n = nombre.to_lowercase();
    matches!(n.as_str(),
        "authorization" | "cookie" | "proxy-authorization"
        | "x-api-key" | "api-key" | "x-auth-token" | "x-access-token")
        || n.contains("token") || n.contains("secret")
        || n.contains("password") || n.ends_with("-key")
}

/// Método tras una redirección y si se pierde el cuerpo:
/// 303 convierte todo (menos HEAD) en GET; 301/302 convierten
/// POST en GET, como hacen los navegadores; 307/308 conservan.
fn metodo_tras_redireccion(codigo: u16, metodo: &str) -> (String, bool) {
    match codigo {
        303 if metodo != "HEAD" => ("GET".to_string(), true),
        301 | 302 if metodo == "POST" => ("GET".to_string(), true),
        _ => (metodo.to_string(), false),
    }
}

fn error_reqwest(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "la llamada tardó demasiado (timeout)".to_string()
    } else if e.is_connect() {
        format!("no se pudo conectar: {e}")
    } else {
        e.to_string()
    }
}

// ===== Diagnóstico HTTPS =====

/// Verificador que acepta cualquier certificado pero guarda la
/// cadena recibida, para poder enseñarla aunque sea inválida. La
/// validez real se comprueba aparte con las raíces del sistema.
#[derive(Debug)]
struct CapturaCertificados {
    cadena: Mutex<Vec<Vec<u8>>>,
    proveedor: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for CapturaCertificados {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let mut cadena = vec![end_entity.as_ref().to_vec()];
        cadena.extend(intermediates.iter().map(|c| c.as_ref().to_vec()));
        *self.cadena.lock().unwrap() = cadena;
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message, cert, dss, &self.proveedor.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message, cert, dss, &self.proveedor.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.proveedor.signature_verification_algorithms.supported_schemes()
    }
}

struct ResultadoTls {
    version: String,
    cifrado: String,
    alpn: Option<String>,
    cadena: Vec<Vec<u8>>,
    ms: u64,
    respuesta_http: Option<(u16, Vec<(String, String)>)>,
}

/// Handshake TLS contra host:puerto con el SNI dado. Si `verificar`
/// es true usa las raíces públicas (webpki) y falla si el
/// certificado no es válido; si es false captura la cadena sea
/// cual sea. Tras el handshake pide HEAD ruta para ver el servidor.
async fn handshake_tls(
    ip: IpAddr, puerto: u16, sni: &str, ruta: &str, verificar: bool,
) -> Result<ResultadoTls, String> {
    let proveedor = Arc::new(rustls::crypto::ring::default_provider());
    let captura = Arc::new(CapturaCertificados {
        cadena: Mutex::new(Vec::new()),
        proveedor: proveedor.clone(),
    });
    let builder = rustls::ClientConfig::builder_with_provider(proveedor)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let mut config = if verificar {
        let mut raices = rustls::RootCertStore::empty();
        raices.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(raices).with_no_client_auth()
    } else {
        builder.dangerous()
            .with_custom_certificate_verifier(captura.clone())
            .with_no_client_auth()
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let nombre = rustls::pki_types::ServerName::try_from(sni.to_string())
        .map_err(|_| format!("nombre SNI no válido: {sni}"))?;
    let mut conexion = rustls::ClientConnection::new(Arc::new(config), nombre)
        .map_err(|e| e.to_string())?;
    let inicio = Instant::now();
    let mut socket = tokio::time::timeout(Duration::from_secs(10),
        tokio::net::TcpStream::connect(SocketAddr::new(ip, puerto))).await
        .map_err(|_| "la conexión TCP tardó demasiado".to_string())?
        .map_err(|e| format!("no se pudo conectar por TCP: {e}"))?;
    // Bucle de handshake con E/S asíncrona sobre rustls síncrono.
    use std::io::{Read as _, Write as _};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = [0u8; 16384];
    let limite = Instant::now() + Duration::from_secs(15);
    while conexion.is_handshaking() {
        if Instant::now() > limite {
            return Err("el handshake TLS tardó demasiado".to_string());
        }
        let mut salida = Vec::new();
        conexion.write_tls(&mut salida).map_err(|e| e.to_string())?;
        if !salida.is_empty() {
            socket.write_all(&salida).await
                .map_err(|e| format!("error enviando TLS: {e}"))?;
        }
        if conexion.wants_read() {
            let n = tokio::time::timeout(Duration::from_secs(10),
                socket.read(&mut buf)).await
                .map_err(|_| "el servidor no respondió al handshake".to_string())?
                .map_err(|e| format!("error leyendo TLS: {e}"))?;
            if n == 0 {
                return Err("el servidor cerró la conexión durante el handshake".to_string());
            }
            conexion.read_tls(&mut &buf[..n]).map_err(|e| e.to_string())?;
            conexion.process_new_packets()
                .map_err(|e| format!("certificado o TLS rechazado: {e}"))?;
        }
    }
    // Vaciar lo que quede por enviar (Finished, etc.).
    let mut salida = Vec::new();
    conexion.write_tls(&mut salida).map_err(|e| e.to_string())?;
    if !salida.is_empty() {
        let _ = socket.write_all(&salida).await;
    }
    let ms = inicio.elapsed().as_millis() as u64;
    let version = conexion.protocol_version()
        .map(|v| format!("{v:?}")).unwrap_or_default();
    let cifrado = conexion.negotiated_cipher_suite()
        .map(|c| format!("{:?}", c.suite())).unwrap_or_default();
    let alpn = conexion.alpn_protocol()
        .map(|p| String::from_utf8_lossy(p).to_string());
    let cadena = if verificar {
        conexion.peer_certificates()
            .map(|certs| certs.iter().map(|c| c.as_ref().to_vec()).collect())
            .unwrap_or_default()
    } else {
        captura.cadena.lock().unwrap().clone()
    };

    // Petición HEAD de prueba sobre la conexión ya abierta.
    let respuesta_http = async {
        let peticion = format!(
            "HEAD {ruta} HTTP/1.1\r\nHost: {sni}\r\nUser-Agent: Farant/1.0\r\nConnection: close\r\n\r\n");
        conexion.writer().write_all(peticion.as_bytes()).ok()?;
        let mut salida = Vec::new();
        conexion.write_tls(&mut salida).ok()?;
        socket.write_all(&salida).await.ok()?;
        let mut datos = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5),
                socket.read(&mut buf)).await.ok()?.ok()?;
            if n == 0 { break; }
            conexion.read_tls(&mut &buf[..n]).ok()?;
            conexion.process_new_packets().ok()?;
            let mut claro = [0u8; 8192];
            loop {
                match conexion.reader().read(&mut claro) {
                    Ok(0) => break,
                    Ok(m) => datos.extend_from_slice(&claro[..m]),
                    Err(_) => break,
                }
            }
            if datos.windows(4).any(|w| w == b"\r\n\r\n") || datos.len() > 32768 {
                break;
            }
        }
        let texto = String::from_utf8_lossy(&datos).to_string();
        let mut lineas = texto.lines();
        let codigo = lineas.next()?
            .split_whitespace().nth(1)?.parse::<u16>().ok()?;
        let cabeceras = lineas
            .take_while(|l| !l.is_empty())
            .filter_map(|l| l.split_once(':')
                .map(|(n, v)| (n.trim().to_string(), v.trim().to_string())))
            .collect();
        Some((codigo, cabeceras))
    }.await;

    Ok(ResultadoTls { version, cifrado, alpn, cadena, ms, respuesta_http })
}

fn info_certificado(der: &[u8]) -> Value {
    use x509_parser::prelude::*;
    let Ok((_, cert)) = X509Certificate::from_der(der) else {
        return json!({"error": "no se pudo leer el certificado"});
    };
    let ahora = chrono::Utc::now().timestamp();
    let desde = cert.validity().not_before.timestamp();
    let hasta = cert.validity().not_after.timestamp();
    let dias = (hasta - ahora) / 86400;
    let sans: Vec<String> = cert.subject_alternative_name()
        .ok().flatten()
        .map(|ext| ext.value.general_names.iter().filter_map(|n| match n {
            GeneralName::DNSName(d) => Some(d.to_string()),
            GeneralName::IPAddress(b) => {
                if b.len() == 4 {
                    Some(IpAddr::from([b[0], b[1], b[2], b[3]]).to_string())
                } else if b.len() == 16 {
                    let mut o = [0u8; 16];
                    o.copy_from_slice(b);
                    Some(IpAddr::from(o).to_string())
                } else { None }
            }
            _ => None,
        }).collect())
        .unwrap_or_default();
    json!({
        "sujeto": cert.subject().to_string(),
        "emisor": cert.issuer().to_string(),
        "nombres": sans,
        "desde": chrono::DateTime::from_timestamp(desde, 0)
            .map(|f| f.to_rfc3339()),
        "hasta": chrono::DateTime::from_timestamp(hasta, 0)
            .map(|f| f.to_rfc3339()),
        "dias_restantes": dias,
        "caducado": ahora > hasta,
        "aun_no_valido": ahora < desde,
        "autofirmado": cert.subject() == cert.issuer(),
        "serie": cert.serial.to_string(),
        "algoritmo_firma": cert.signature_algorithm.algorithm.to_string(),
    })
}

async fn https(destino: &str, opciones: &Value) -> Value {
    // Acepta "ejemplo.com", "ejemplo.com:8443" o una URL completa.
    let texto = destino.trim();
    let (host, puerto_url, ruta_url) = if texto.contains("://") {
        match reqwest::Url::parse(texto) {
            Ok(u) => (u.host_str().unwrap_or("").to_string(),
                      u.port(), {
                          let p = u.path().to_string();
                          if p.is_empty() { "/".to_string() } else { p }
                      }),
            Err(_) => return json!({"ok": false,
                "error": "escribe un host o una URL https válida"}),
        }
    } else if let Some((h, p)) = texto.rsplit_once(':') {
        if !h.contains(':') {
            (h.to_string(), p.parse::<u16>().ok(), "/".to_string())
        } else {
            (texto.to_string(), None, "/".to_string())
        }
    } else {
        (texto.to_string(), None, "/".to_string())
    };
    if !host_valido(&host) {
        return json!({"ok": false,
            "error": "escribe un host o una IP válidos, sin espacios"});
    }
    let puerto = opt_u64(opciones, "puerto",
        puerto_url.unwrap_or(443) as u64, 1, 65535) as u16;
    let sni = {
        let s = opt_texto(opciones, "sni");
        if s.is_empty() { host.clone() } else { s }
    };
    if !host_valido(&sni) {
        return json!({"ok": false, "error": "el SNI no es válido"});
    }
    let ruta = {
        let r = opt_texto(opciones, "ruta");
        if r.is_empty() { ruta_url } else if r.starts_with('/') { r }
        else { format!("/{r}") }
    };
    let (ips, dns_ms) = match resolver(&host, puerto).await {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "error": e}),
    };
    // Se prueba cada IP resuelta (máx. 4), como en telnet: una IP
    // caída no debe dar el HTTPS por caído si otra responde. En
    // cada una, primero con verificación real; si el certificado
    // no verifica, otra vez capturando la cadena para poder
    // enseñarlo igualmente, y se sigue probando por si otra IP sí
    // presenta un certificado válido.
    let mut elegido: Option<(IpAddr, ResultadoTls, bool, Value)> = None;
    let mut ultimo_error = String::new();
    for ip in ips.iter().take(4) {
        match handshake_tls(*ip, puerto, &sni, &ruta, true).await {
            Ok(t) => {
                elegido = Some((*ip, t, true, Value::Null));
                break;
            }
            Err(e) if e.starts_with("certificado o TLS rechazado") => {
                match handshake_tls(*ip, puerto, &sni, &ruta, false).await {
                    Ok(t) => {
                        if elegido.is_none() {
                            elegido = Some((*ip, t, false, json!(e)));
                        }
                    }
                    Err(e2) => ultimo_error = e2,
                }
            }
            Err(e) => ultimo_error = e,
        }
    }
    let Some((ip, tls, valido, error_verificacion)) = elegido else {
        return json!({"ok": false,
            "error": if ultimo_error.is_empty() {
                "no se pudo conectar por TLS en ninguna de las IP resueltas".to_string()
            } else { ultimo_error },
            "ips": ips_json(&ips), "dns_ms": dns_ms});
    };
    let certificados: Vec<Value> = tls.cadena.iter()
        .map(|der| info_certificado(der)).collect();
    let principal = certificados.first().cloned().unwrap_or_else(|| json!({}));
    let dias = principal["dias_restantes"].as_i64().unwrap_or(0);

    // ¿El puerto 80 redirige a https?
    let redireccion_http = if puerto == 443 {
        comprobar_redireccion_http(&host, ip).await
    } else { Value::Null };

    let (codigo_http, cabeceras_http) = match &tls.respuesta_http {
        Some((codigo, cabeceras)) => (*codigo, cabeceras.clone()),
        None => (0, Vec::new()),
    };
    let hsts = cabeceras_http.iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("strict-transport-security"));
    let servidor_http = cabeceras_http.iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("server"))
        .map(|(_, v)| v.clone());

    let mut avisos = Vec::new();
    if !valido {
        avisos.push("El certificado no es válido para este host (cadena, nombre o caducidad).".to_string());
    }
    if principal["caducado"].as_bool() == Some(true) {
        avisos.push("El certificado está caducado.".to_string());
    } else if dias < 30 {
        avisos.push(format!("El certificado caduca en {dias} días."));
    }
    if principal["autofirmado"].as_bool() == Some(true) {
        avisos.push("Certificado autofirmado.".to_string());
    }
    if tls.version.contains("TLSv1_0") || tls.version.contains("TLSv1_1") {
        avisos.push(format!("Versión TLS antigua: {}.", tls.version));
    }
    if codigo_http > 0 && !hsts {
        avisos.push("Sin cabecera HSTS.".to_string());
    }
    json!({
        "ok": valido && dias >= 0,
        "resumen": if valido {
            format!("Certificado válido, caduca en {dias} días ({})", tls.version)
        } else {
            "Certificado no válido".to_string()
        },
        "host": host,
        "puerto": puerto,
        "sni": sni,
        "ips": ips_json(&ips),
        "ip_conectada": ip.to_string(),
        "dns_ms": dns_ms,
        "handshake_ms": tls.ms,
        "version_tls": tls.version,
        "cifrado": tls.cifrado,
        "alpn": tls.alpn,
        "certificado_valido": valido,
        "error_verificacion": error_verificacion,
        "certificado": principal,
        "cadena": certificados,
        "codigo_http": if codigo_http > 0 { json!(codigo_http) } else { Value::Null },
        "servidor_http": servidor_http,
        "hsts": hsts,
        "cabeceras_http": cabeceras_http.iter()
            .map(|(n, v)| json!({"nombre": n, "valor": v}))
            .collect::<Vec<_>>(),
        "redireccion_http": redireccion_http,
        "avisos": avisos,
    })
}

/// GET http://host/ y mira si redirige a https.
async fn comprobar_redireccion_http(host: &str, ip: IpAddr) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let conexion = tokio::time::timeout(Duration::from_secs(5),
        tokio::net::TcpStream::connect(SocketAddr::new(ip, 80))).await;
    let Ok(Ok(mut socket)) = conexion else {
        return json!({"responde": false});
    };
    let peticion = format!(
        "HEAD / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Farant/1.0\r\nConnection: close\r\n\r\n");
    if socket.write_all(peticion.as_bytes()).await.is_err() {
        return json!({"responde": false});
    }
    let mut buf = [0u8; 4096];
    let n = match tokio::time::timeout(Duration::from_secs(5),
        socket.read(&mut buf)).await {
        Ok(Ok(n)) => n,
        _ => return json!({"responde": false}),
    };
    let texto = String::from_utf8_lossy(&buf[..n]).to_string();
    let codigo = texto.lines().next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok());
    let ubicacion = texto.lines()
        .find(|l| l.to_lowercase().starts_with("location:"))
        .map(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
        .flatten();
    json!({
        "responde": true,
        "codigo": codigo,
        "ubicacion": ubicacion,
        "redirige_a_https": ubicacion.as_deref()
            .map(|u| u.to_lowercase().starts_with("https://"))
            .unwrap_or(false),
    })
}


// ===== Telnet (conexión TCP) =====

/// Servicio probable según el puerto, solo orientativo.
fn servicio_probable(puerto: u16) -> Option<&'static str> {
    Some(match puerto {
        21 => "FTP", 22 => "SSH", 23 => "Telnet", 25 => "SMTP",
        53 => "DNS", 80 => "HTTP", 110 => "POP3", 143 => "IMAP",
        389 => "LDAP", 443 => "HTTPS", 445 => "SMB", 465 => "SMTPS",
        587 => "SMTP (envío)", 636 => "LDAPS", 993 => "IMAPS",
        995 => "POP3S", 1433 => "SQL Server", 1521 => "Oracle",
        3306 => "MySQL/MariaDB", 3389 => "RDP", 5432 => "PostgreSQL",
        5900 => "VNC", 6379 => "Redis", 8080 => "HTTP alternativo",
        8443 => "HTTPS alternativo", 9200 => "Elasticsearch",
        11211 => "Memcached", 27017 => "MongoDB",
        _ => return None,
    })
}


/// Puertos esperados escritos como «443, 80/tcp, 53/udp» (sin
/// protocolo = TCP). Varios, sin duplicados, 1..=65535.
pub fn analizar_puertos(destino: &str)
    -> Result<Vec<(String, u16)>, String>
{
    let mut puertos: Vec<(String, u16)> = Vec::new();
    for parte in destino.split(|c: char| c == ',' || c == ';'
                               || c.is_whitespace()) {
        let parte = parte.trim().to_lowercase();
        if parte.is_empty() { continue; }
        let (protocolo, numero) = match parte.split_once('/') {
            Some((a, b)) if a == "tcp" || a == "udp" => (a, b),
            Some((a, b)) if b == "tcp" || b == "udp" => (b, a),
            Some(_) => return Err(format!(
                "«{parte}» no es un puerto válido: escribe 443, \
                 443/tcp o 53/udp")),
            None => ("tcp", parte.as_str()),
        };
        let puerto: u16 = numero.parse().ok()
            .filter(|p| *p >= 1)
            .ok_or_else(|| format!(
                "«{parte}» no es un puerto válido (1 a 65535)"))?;
        let entrada = (protocolo.to_string(), puerto);
        if !puertos.contains(&entrada) { puertos.push(entrada); }
        if puertos.len() > 50 {
            return Err("demasiados puertos (máx. 50)".into());
        }
    }
    if puertos.is_empty() {
        return Err("escribe al menos un puerto, por ejemplo \
                    443, 80/tcp, 53/udp".into());
    }
    Ok(puertos)
}

/// Acción al faltar un puerto en la comprobación programada:
/// ninguna (solo se ve fallando en Monitorización), alerta
/// (warning) o error. Viaja en el resumen para que el centro
/// abra la alerta con ese nivel; la configuración no sale.
pub fn accion_puertos(opciones: &Value) -> &'static str {
    match opciones.get("accion").and_then(|v| v.as_str()) {
        Some("alerta") => "alerta",
        Some("error") => "error",
        _ => "ninguna",
    }
}

/// Puertos en escucha según el sistema operativo: en Linux la
/// tabla del núcleo (/proc/net, TCP en LISTEN y UDP enlazado),
/// en Windows netstat. Identidad protocolo+puerto: la dirección
/// de enlace (0.0.0.0, 127.0.0.1, IPv6) no importa.
fn puertos_en_escucha() -> Result<HashSet<(String, u16)>, String> {
    #[cfg(target_os = "linux")]
    {
        let mut conjunto = HashSet::new();
        let mut leido = false;
        for (ruta, protocolo, estado) in [
            ("/proc/net/tcp", "tcp", "0A"),
            ("/proc/net/tcp6", "tcp", "0A"),
            ("/proc/net/udp", "udp", "07"),
            ("/proc/net/udp6", "udp", "07"),
        ] {
            let Ok(texto) = std::fs::read_to_string(ruta) else {
                continue;
            };
            leido = true;
            for linea in texto.lines().skip(1) {
                let campos: Vec<&str> = linea.split_whitespace().collect();
                if campos.len() < 4 || campos[3] != estado { continue; }
                if let Some((_, puerto_hex)) = campos[1].rsplit_once(':') {
                    if let Ok(puerto) =
                        u16::from_str_radix(puerto_hex, 16) {
                        if puerto >= 1 {
                            conjunto.insert(
                                (protocolo.to_string(), puerto));
                        }
                    }
                }
            }
        }
        if leido { return Ok(conjunto); }
        Err("no se pudo leer la tabla de puertos del sistema".into())
    }
    #[cfg(target_os = "windows")]
    {
        let mut comando = std::process::Command::new("netstat");
        comando.args(["-ano"]);
        // Timeout duro: un netstat colgado no congela el ciclo.
        let (ok, salida, _) = crate::ejecutar_con_limite_completo(
            comando, 8, 8 * 1024 * 1024)
            .map_err(|e| format!("no se pudo ejecutar netstat: {e}"))?;
        if !ok {
            return Err("netstat ha fallado al leer los puertos".into());
        }
        let texto = String::from_utf8_lossy(&salida);
        let mut conjunto = HashSet::new();
        for linea in texto.lines() {
            let campos: Vec<&str> = linea.split_whitespace().collect();
            if campos.len() < 4 { continue; }
            let protocolo = match campos[0] {
                "TCP" if campos.iter().any(|c| *c == "LISTENING") =>
                    "tcp",
                "UDP" => "udp",
                _ => continue,
            };
            if let Some((_, puerto)) = campos[1].rsplit_once(':') {
                if let Ok(puerto) = puerto.parse::<u16>() {
                    if puerto >= 1 {
                        conjunto.insert((protocolo.to_string(), puerto));
                    }
                }
            }
        }
        Ok(conjunto)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err("sistema no soportado para puertos en escucha".into())
    }
}

/// Herramienta «puertos»: ¿escuchan en esta máquina los puertos
/// esperados? Sin red: se lee la tabla del sistema.
fn puertos(destino: &str, opciones: &Value) -> Value {
    let esperados = match analizar_puertos(destino) {
        Ok(p) => p,
        Err(e) => return json!({ "ok": false, "error": e,
                                 "resumen": "Puertos no válidos" }),
    };
    let en_escucha = match puertos_en_escucha() {
        Ok(c) => c,
        Err(e) => return json!({ "ok": false, "error": e,
                                 "resumen": "No se pudieron leer los \
                                             puertos en escucha" }),
    };
    let mut detalle = Vec::new();
    let mut faltan: Vec<String> = Vec::new();
    let mut lineas: Vec<String> = Vec::new();
    for (protocolo, puerto) in &esperados {
        let escucha = en_escucha.contains(&(protocolo.clone(), *puerto));
        let nombre = format!("{puerto}/{protocolo}");
        if !escucha { faltan.push(nombre.clone()); }
        lineas.push(format!("{nombre} — {}",
            if escucha { "en escucha" } else { "no escucha" }));
        detalle.push(json!({
            "puerto": puerto, "protocolo": protocolo,
            "escucha": escucha,
        }));
    }
    let ok = faltan.is_empty();
    let resumen = if ok {
        if esperados.len() == 1 {
            format!("{}/{} en escucha", esperados[0].1, esperados[0].0)
        } else {
            format!("{}/{} puertos en escucha",
                    esperados.len(), esperados.len())
        }
    } else if faltan.len() == 1 {
        format!("No escucha {}", faltan[0])
    } else {
        format!("No escuchan {} de {} puertos: {}",
                faltan.len(), esperados.len(), faltan.join(", "))
    };
    json!({
        "ok": ok,
        "resumen": resumen,
        "salida": lineas.join("\n"),
        "puertos": detalle,
        "faltan": faltan,
        "accion": accion_puertos(opciones),
        "error": if ok { Value::Null } else {
            json!(format!("No escucha: {}", faltan.join(", ")))
        },
    })
}

/// Quita las secuencias de negociación telnet (IAC …) de lo
/// recibido y dice si las había. El resto se devuelve como texto.
fn limpiar_telnet(bytes: &[u8]) -> (String, bool) {
    const IAC: u8 = 255;
    let mut limpio = Vec::with_capacity(bytes.len());
    let mut negociacion = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == IAC && i + 1 < bytes.len() {
            negociacion = true;
            match bytes[i + 1] {
                IAC => { limpio.push(IAC); i += 2; }
                // SB … SE: subnegociación, se salta entera.
                250 => {
                    i += 2;
                    while i + 1 < bytes.len()
                        && !(bytes[i] == IAC && bytes[i + 1] == 240) {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                }
                // WILL/WONT/DO/DONT llevan un byte de opción.
                251..=254 => { i += 3; }
                _ => { i += 2; }
            }
        } else {
            limpio.push(bytes[i]);
            i += 1;
        }
    }
    (String::from_utf8_lossy(&limpio).to_string(), negociacion)
}

/// Lee lo que el servicio mande hasta que calle `espera` o se
/// llegue al tope. Devuelve los bytes leídos.
async fn leer_respuesta(
    socket: &mut tokio::net::TcpStream, espera: Duration,
) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut datos = Vec::new();
    let mut buf = [0u8; 4096];
    // Primera lectura con la espera completa; si llega algo, se
    // sigue leyendo con esperas cortas hasta que calle.
    let mut limite = espera;
    loop {
        if datos.len() >= 16384 { break; }
        match tokio::time::timeout(limite, socket.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => {
                datos.extend_from_slice(&buf[..n]);
                limite = Duration::from_millis(400);
            }
        }
    }
    datos
}

fn clasificar_error_tcp(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionRefused =>
            "conexión rechazada: el host responde pero nada escucha en ese puerto".to_string(),
        TimedOut =>
            "sin respuesta: un cortafuegos filtra el puerto o el host está caído".to_string(),
        HostUnreachable | NetworkUnreachable =>
            "host o red inalcanzable desde este servidor".to_string(),
        _ => format!("error de conexión: {e}"),
    }
}

async fn telnet(destino: &str, opciones: &Value) -> Value {
    // Acepta "ejemplo.com" o "ejemplo.com:22".
    let texto = destino.trim();
    let (host, puerto_destino) = if let Some((h, p)) = texto.rsplit_once(':') {
        if !h.contains(':') && p.parse::<u16>().is_ok() {
            (h.to_string(), p.parse::<u16>().ok())
        } else {
            (texto.to_string(), None)
        }
    } else {
        (texto.to_string(), None)
    };
    let host = host.trim_matches(|c| c == '[' || c == ']').to_string();
    if !host_valido(&host) {
        return json!({"ok": false,
            "error": "escribe un host o una IP válidos, sin espacios"});
    }
    let puerto = opt_u64(opciones, "puerto",
        puerto_destino.unwrap_or(23) as u64, 1, 65535) as u16;
    let timeout_s = opt_u64(opciones, "timeout_s", 10, 1, 30);
    let espera_banner_ms = opt_u64(opciones, "espera_banner_ms", 2000, 0, 10000);
    let texto_enviar = opciones.get("texto_enviar")
        .and_then(|v| v.as_str()).unwrap_or("").to_string();
    if texto_enviar.len() > 4096 {
        return json!({"ok": false,
            "error": "el texto a enviar es demasiado grande (máx. 4 KB)"});
    }
    let enviar_crlf = opt_bool(opciones, "enviar_crlf", true);

    let (ips, dns_ms) = match resolver(&host, puerto).await {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "error": e}),
    };

    // Se prueba cada IP resuelta (máx. 4) hasta que una conecte:
    // así se ve si, por ejemplo, IPv6 está roto y IPv4 va.
    let mut intentos = Vec::new();
    let mut conectado = None;
    for ip in ips.iter().take(4) {
        let inicio = Instant::now();
        let intento = tokio::time::timeout(
            Duration::from_secs(timeout_s),
            tokio::net::TcpStream::connect(SocketAddr::new(*ip, puerto)),
        ).await;
        let ms = inicio.elapsed().as_millis() as u64;
        match intento {
            Ok(Ok(socket)) => {
                intentos.push(json!({"ip": ip.to_string(), "ok": true,
                                     "ms": ms, "error": Value::Null}));
                conectado = Some((*ip, socket, ms));
                break;
            }
            Ok(Err(e)) => intentos.push(json!({"ip": ip.to_string(),
                "ok": false, "ms": ms, "error": clasificar_error_tcp(&e)})),
            Err(_) => intentos.push(json!({"ip": ip.to_string(),
                "ok": false, "ms": ms,
                "error": "sin respuesta: un cortafuegos filtra el puerto o el host está caído"})),
        }
    }
    let Some((ip, mut socket, tcp_ms)) = conectado else {
        let error = intentos.last()
            .and_then(|i| i["error"].as_str()).unwrap_or("no se pudo conectar")
            .to_string();
        return json!({
            "ok": false,
            "resumen": format!("No conecta a {host}:{puerto}"),
            "error": error,
            "host": host, "puerto": puerto,
            "servicio_probable": servicio_probable(puerto),
            "ips": ips_json(&ips), "dns_ms": dns_ms,
            "intentos": intentos,
            "avisos": [],
        });
    };
    let direccion_local = socket.local_addr().map(|a| a.to_string()).ok();

    // Banner inicial, si el servicio saluda primero (SSH, SMTP…).
    let banner_bytes = if espera_banner_ms > 0 {
        leer_respuesta(&mut socket,
                       Duration::from_millis(espera_banner_ms)).await
    } else { Vec::new() };
    let (banner, negociacion) = limpiar_telnet(&banner_bytes);

    // Texto opcional a enviar y su respuesta.
    let mut respuesta = String::new();
    let mut respuesta_bytes = 0usize;
    let mut enviado = false;
    if !texto_enviar.is_empty() {
        use tokio::io::AsyncWriteExt;
        let mut datos = texto_enviar.clone();
        if enviar_crlf && !datos.ends_with('\n') { datos.push_str("\r\n"); }
        if socket.write_all(datos.as_bytes()).await.is_ok() {
            enviado = true;
            let bytes = leer_respuesta(&mut socket,
                Duration::from_millis(espera_banner_ms.max(1000))).await;
            respuesta_bytes = bytes.len();
            respuesta = limpiar_telnet(&bytes).0;
        }
    }

    let mut avisos = Vec::new();
    if banner_bytes.is_empty() && !enviado {
        avisos.push("Conecta, pero el servicio no manda banner: muchos esperan a que el cliente hable primero. Prueba a enviar un texto.".to_string());
    }
    if puerto == 23 {
        avisos.push("Telnet va sin cifrar: no lo uses con credenciales.".to_string());
    }
    if intentos.len() > 1 {
        avisos.push("Alguna IP resuelta no conectó; mira los intentos.".to_string());
    }
    json!({
        "ok": true,
        "resumen": format!("Conectado a {host}:{puerto} en {tcp_ms} ms"),
        "host": host,
        "puerto": puerto,
        "servicio_probable": servicio_probable(puerto),
        "ips": ips_json(&ips),
        "dns_ms": dns_ms,
        "intentos": intentos,
        "ip_conectada": ip.to_string(),
        "tcp_ms": tcp_ms,
        "direccion_local": direccion_local,
        "banner": recortar(banner.trim_end(), 4000),
        "banner_bytes": banner_bytes.len(),
        "negociacion_telnet": negociacion,
        "enviado": enviado,
        "respuesta": recortar(respuesta.trim_end(), 4000),
        "respuesta_bytes": respuesta_bytes,
        "avisos": avisos,
    })
}

fn recortar(texto: &str, max: usize) -> String {
    if texto.len() <= max {
        texto.to_string()
    } else {
        let mut corte = max;
        while !texto.is_char_boundary(corte) { corte -= 1; }
        format!("{}…", &texto[..corte])
    }
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn host_valido_rechaza_opciones_y_espacios() {
        assert!(host_valido("ejemplo.com"));
        assert!(host_valido("192.168.1.1"));
        assert!(!host_valido("-c"));
        assert!(!host_valido("ejemplo.com; rm -rf /"));
        assert!(!host_valido("con espacio.com"));
        assert!(!host_valido(""));
    }

    #[test]
    fn redirecciones_no_filtran_credenciales_ni_repiten_post() {
        assert!(cabecera_sensible("Authorization"));
        assert!(cabecera_sensible("Cookie"));
        assert!(cabecera_sensible("X-Api-Key"));
        assert!(cabecera_sensible("x-access-token"));
        assert!(!cabecera_sensible("Accept"));
        assert!(!cabecera_sensible("Content-Type"));
        // 301/302/303: POST pasa a GET sin cuerpo.
        for codigo in [301, 302, 303] {
            assert_eq!(metodo_tras_redireccion(codigo, "POST"),
                       ("GET".to_string(), true));
        }
        // 303 convierte también PUT; HEAD se queda HEAD.
        assert_eq!(metodo_tras_redireccion(303, "PUT"),
                   ("GET".to_string(), true));
        assert_eq!(metodo_tras_redireccion(303, "HEAD"),
                   ("HEAD".to_string(), false));
        // 307/308 conservan método y cuerpo.
        for codigo in [307, 308] {
            assert_eq!(metodo_tras_redireccion(codigo, "POST"),
                       ("POST".to_string(), false));
        }
    }

    #[test]
    fn analiza_ping_linux_y_windows() {
        let linux = "64 bytes from 1.1.1.1: icmp_seq=1 ttl=57 time=12.3 ms\n\
                     64 bytes from 1.1.1.1: icmp_seq=2 ttl=57 time=11.8 ms\n";
        let r = analizar_ping(linux);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["ms"], json!(12.3));
        assert_eq!(r[0]["ttl"], json!(57));
        let windows = "Respuesta desde 1.1.1.1: bytes=32 tiempo=9ms TTL=57\r\n\
                       Respuesta desde 1.1.1.1: bytes=32 tiempo<1ms TTL=57\r\n";
        let r = analizar_ping(windows);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["ms"], json!(9.0));
        assert_eq!(r[1]["ms"], json!(1.0));
    }

    // Pruebas contra destinos reales, solo a mano:
    // cargo test herramientas -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn ping_real() {
        let r = ejecutar(&json!({"tipo": "ping", "destino": "1.1.1.1",
            "opciones": {"paquetes": 3}})).await;
        println!("{}", serde_json::to_string_pretty(&r).unwrap());
        assert_eq!(r["ok"], json!(true));
    }

    #[tokio::test]
    #[ignore]
    async fn webservice_real() {
        let r = ejecutar(&json!({"tipo": "webservice",
            "destino": "https://farant.es/salud",
            "opciones": {"metodo": "GET"}})).await;
        println!("{}", serde_json::to_string_pretty(&r).unwrap());
        assert_eq!(r["codigo"], json!(200));
    }

    #[tokio::test]
    #[ignore]
    async fn https_real() {
        let r = ejecutar(&json!({"tipo": "https",
            "destino": "farant.es", "opciones": {}})).await;
        println!("{}", serde_json::to_string_pretty(&r).unwrap());
        assert_eq!(r["certificado_valido"], json!(true));
    }


    #[test]
    fn analiza_puertos_varios_y_rechaza_malos() {
        let p = analizar_puertos("443, 80/tcp 53/udp, 443").unwrap();
        assert_eq!(p, vec![("tcp".to_string(), 443),
                            ("tcp".to_string(), 80),
                            ("udp".to_string(), 53)]);
        assert!(analizar_puertos("").is_err());
        assert!(analizar_puertos("0").is_err());
        assert!(analizar_puertos("70000").is_err());
        assert!(analizar_puertos("443/sctp").is_err());
    }

    #[tokio::test]
    async fn puertos_detecta_escucha_y_ausencia() {
        let escucha = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let puerto = escucha.local_addr().unwrap().port();
        let r = ejecutar(&json!({"tipo": "puertos",
            "destino": format!("{puerto}/tcp"),
            "opciones": {"accion": "error"}})).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["accion"], json!("error"));
        drop(escucha);
        let r = ejecutar(&json!({"tipo": "puertos",
            "destino": format!("{puerto}/tcp"),
            "opciones": {}})).await;
        assert_eq!(r["ok"], json!(false), "{r}");
        assert_eq!(r["accion"], json!("ninguna"));
    }

    #[test]
    fn limpia_negociacion_telnet() {
        // IAC WILL ECHO, IAC DO TERMINAL-TYPE + texto normal.
        let datos = [255, 251, 1, 255, 253, 24, b'H', b'o', b'l', b'a', b'\r', b'\n'];
        let (texto, negociacion) = limpiar_telnet(&datos);
        assert_eq!(texto, "Hola\r\n");
        assert!(negociacion);
        let (texto, negociacion) = limpiar_telnet(b"SSH-2.0-OpenSSH\r\n");
        assert_eq!(texto, "SSH-2.0-OpenSSH\r\n");
        assert!(!negociacion);
    }

    #[tokio::test]
    async fn telnet_lee_banner_y_respuesta() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let escucha = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let puerto = escucha.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = escucha.accept().await.unwrap();
            socket.write_all(b"220 servicio listo\r\n").await.unwrap();
            let mut buf = [0u8; 64];
            let n = socket.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).contains("HELO"));
            socket.write_all(b"250 hola\r\n").await.unwrap();
        });
        let r = ejecutar(&json!({"tipo": "telnet", "destino": "127.0.0.1",
            "opciones": {"puerto": puerto, "texto_enviar": "HELO farant",
                         "espera_banner_ms": 1000}})).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert!(r["banner"].as_str().unwrap().contains("220"));
        assert!(r["respuesta"].as_str().unwrap().contains("250"));
    }

    #[tokio::test]
    async fn telnet_puerto_cerrado_rechaza() {
        // Puerto libre y cerrado al momento: conexión rechazada.
        let escucha = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let puerto = escucha.local_addr().unwrap().port();
        drop(escucha);
        let r = ejecutar(&json!({"tipo": "telnet",
            "destino": format!("127.0.0.1:{puerto}"),
            "opciones": {"timeout_s": 2}})).await;
        assert_eq!(r["ok"], json!(false), "{r}");
        assert!(r["error"].as_str().unwrap().contains("rechazada"), "{r}");
    }

    #[tokio::test]
    #[ignore]
    async fn telnet_real() {
        let r = ejecutar(&json!({"tipo": "telnet",
            "destino": "farant.es:443", "opciones": {}})).await;
        println!("{}", serde_json::to_string_pretty(&r).unwrap());
        assert_eq!(r["ok"], json!(true));
    }

}
