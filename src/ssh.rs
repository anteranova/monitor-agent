// Inicios de sesión SSH: al entrar al detalle de OpenSSH (con el
// check «Monitorizar inicios de sesión» activado en la configuración
// del agente) el centro lanza un task y aquí se lee el log de
// autenticación del propio servidor — incluidos los rotados, también
// comprimidos — para devolver los intentos correctos y fallidos de
// la última semana en orden cronológico. Nada se guarda en el
// centro: la lista viaja solo en la respuesta del task.
use std::io::Read;

const SEMANA_SEGUNDOS: i64 = 7 * 24 * 3600;
/// Tope de eventos devueltos: con fuerza bruta puede haber decenas
/// de miles en una semana; se devuelven los más recientes y se
/// indica el total.
const MAX_EVENTOS: usize = 2000;
/// Tope de lectura descomprimida entre todos los ficheros.
const MAX_BYTES: u64 = 128 * 1024 * 1024;

#[derive(serde::Serialize, Clone, PartialEq, Debug)]
pub struct InicioSesion {
    /// Segundos Unix.
    pub fecha: i64,
    /// "correcto" o "fallido".
    pub resultado: String,
    pub usuario: String,
    pub ip: String,
    /// publickey, password, keyboard-interactive… o "usuario inválido".
    pub metodo: String,
}

/// Fecha de una línea: ISO al principio (rsyslog moderno) o el
/// formato clásico de syslog «Dec 20 21:51:41» sin año (se asume el
/// año en curso; si queda en el futuro, el anterior). Hora local
/// del servidor en el formato clásico.
fn fecha_linea(linea: &str, ahora: i64) -> Option<i64> {
    let primera = linea.split_whitespace().next()?;
    if let Ok(fecha) = chrono::DateTime::parse_from_rfc3339(primera) {
        return Some(fecha.timestamp());
    }
    // «2026-12-20 21:51:41» sin zona (log de OpenSSH en Windows).
    let mut partes = linea.splitn(3, ' ');
    if let (Some(dia), Some(hora)) = (partes.next(), partes.next()) {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(
            &format!("{dia} {hora}"), "%Y-%m-%d %H:%M:%S") {
            return hora_local_a_unix(naive);
        }
    }
    let mut it = linea.split_whitespace();
    let mes = match it.next()? {
        "Jan" => 1, "Feb" => 2, "Mar" => 3, "Apr" => 4,
        "May" => 5, "Jun" => 6, "Jul" => 7, "Aug" => 8,
        "Sep" => 9, "Oct" => 10, "Nov" => 11, "Dec" => 12,
        _ => return None,
    };
    let dia: u32 = it.next()?.parse().ok()?;
    let hora = it.next()?;
    let ano = chrono::DateTime::from_timestamp(ahora, 0)
        .map(|f| chrono::Datelike::year(&f.with_timezone(&chrono::Local)))?;
    for ano in [ano, ano - 1] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(
            &format!("{ano}-{mes:02}-{dia:02} {hora}"), "%Y-%m-%d %H:%M:%S") {
            if let Some(ts) = hora_local_a_unix(naive) {
                if ts <= ahora + 3600 { return Some(ts); }
            }
        }
    }
    None
}

fn hora_local_a_unix(naive: chrono::NaiveDateTime) -> Option<i64> {
    use chrono::TimeZone;
    chrono::Local.from_local_datetime(&naive).earliest()
        .map(|f| f.timestamp())
}

/// Un intento en una línea del log, si lo hay. Formas de sshd:
/// «Accepted publickey for ubuntu from 1.2.3.4 port 22 ssh2»,
/// «Failed password for invalid user admin from 1.2.3.4 port 22»,
/// «Invalid user admin from 1.2.3.4 port 22».
fn analizar_linea(linea: &str, ahora: i64) -> Option<InicioSesion> {
    // Solo líneas de sshd: el auth.log lleva también sudo, cron…
    if !linea.contains("sshd") { return None; }
    let fecha = fecha_linea(linea, ahora)?;
    let palabras: Vec<&str> = linea.split_whitespace().collect();
    let posicion = |buscada: &str| palabras.iter().position(|p| *p == buscada);
    let tras = |i: usize| palabras.get(i + 1).map(|p| p.to_string());
    if let Some(i) = posicion("Accepted") {
        let metodo = tras(i)?;
        let j = posicion("for")?;
        let usuario = tras(j)?;
        let ip = tras(posicion("from")?)?;
        return Some(InicioSesion { fecha, resultado: "correcto".into(),
            usuario, ip, metodo });
    }
    if let Some(i) = posicion("Failed") {
        let metodo = tras(i)?;
        let j = posicion("for")?;
        // «for invalid user admin»: el usuario va tras «user».
        let (usuario, metodo) = if tras(j).as_deref() == Some("invalid") {
            (palabras.get(j + 3).map(|p| p.to_string())?,
             format!("{metodo} (usuario inválido)"))
        } else {
            (tras(j)?, metodo)
        };
        let ip = tras(posicion("from")?)?;
        return Some(InicioSesion { fecha, resultado: "fallido".into(),
            usuario, ip, metodo });
    }
    if linea.contains("Invalid user") {
        let j = posicion("user")?;
        let usuario = tras(j)?;
        let ip = tras(posicion("from")?)?;
        return Some(InicioSesion { fecha, resultado: "fallido".into(),
            usuario, ip, metodo: "usuario inválido".into() });
    }
    None
}

/// sshd escribe «Invalid user» y justo después «Failed … for invalid
/// user» del mismo intento: se queda solo el Failed.
fn deduplicar(eventos: Vec<InicioSesion>) -> Vec<InicioSesion> {
    let mut fallidos: std::collections::HashMap<(String, String), Vec<i64>> =
        std::collections::HashMap::new();
    for e in &eventos {
        if e.resultado == "fallido" && e.metodo != "usuario inválido" {
            fallidos.entry((e.usuario.clone(), e.ip.clone()))
                .or_default().push(e.fecha);
        }
    }
    eventos.into_iter().filter(|e| {
        if e.metodo != "usuario inválido" { return true; }
        !fallidos.get(&(e.usuario.clone(), e.ip.clone()))
            .map(|fechas| fechas.iter().any(|f| (f - e.fecha).abs() <= 2))
            .unwrap_or(false)
    }).collect()
}

/// Lee un fichero (descomprimiendo si es .gz) hasta el tope que
/// quede; devuelve el texto y los bytes consumidos.
fn leer_fichero(ruta: &str, presupuesto: u64) -> (String, u64) {
    let Ok(fichero) = std::fs::File::open(ruta) else {
        return (String::new(), 0);
    };
    let mut lector: Box<dyn Read> = if ruta.ends_with(".gz") {
        Box::new(flate2::read::GzDecoder::new(fichero))
    } else {
        Box::new(fichero)
    };
    let mut datos = Vec::new();
    let _ = lector.by_ref().take(presupuesto).read_to_end(&mut datos);
    let consumidos = datos.len() as u64;
    (String::from_utf8_lossy(&datos).into_owned(), consumidos)
}

/// Patrones a buscar según la ubicación configurada: con * se usa
/// tal cual; sin *, el fichero y sus rotados (auth.log, auth.log.1,
/// auth.log.2.gz…). Sin ubicación, los sitios habituales.
fn patrones(ubicacion: &str) -> Vec<String> {
    let ubicacion = ubicacion.trim();
    if !ubicacion.is_empty() {
        if ubicacion.contains('*') {
            return vec![ubicacion.to_string()];
        }
        return vec![format!("{ubicacion}*")];
    }
    if cfg!(windows) {
        vec!["C:/ProgramData/ssh/logs/sshd.log*".to_string()]
    } else {
        vec!["/var/log/auth.log*".to_string(),
             "/var/log/secure*".to_string()]
    }
}

/// Respuesta del task inicios_sesion_ssh.
pub fn inicios_sesion(ubicacion: &str) -> serde_json::Value {
    let ahora = chrono::Utc::now().timestamp();
    let desde = ahora - SEMANA_SEGUNDOS;
    let mut ficheros: Vec<crate::logs::FicheroLog> = Vec::new();
    for patron in patrones(ubicacion) {
        if let Ok(lista) = crate::logs::listar_ficheros(&patron) {
            ficheros.extend(lista);
        }
        if !ficheros.is_empty() { break; }
    }
    if ficheros.is_empty() {
        return serde_json::json!({ "ok": false,
            "error": "No se encuentra el log de autenticación SSH en este servidor. Revisa la ubicación del log de OpenSSH." });
    }
    // Del más reciente al más antiguo, hasta cubrir la semana y ver
    // si hay datos anteriores; con tope de lectura.
    ficheros.sort_by(|a, b| b.modificado.cmp(&a.modificado));
    let mut eventos: Vec<InicioSesion> = Vec::new();
    let mut presupuesto = MAX_BYTES;
    let mut leidos = 0;
    for fichero in &ficheros {
        if presupuesto == 0 { break; }
        // Un fichero modificado antes de la semana solo sirve para
        // saber que hay más: se lee uno y se para.
        let anterior = fichero.modificado < desde;
        let (texto, consumidos) = leer_fichero(&fichero.ruta, presupuesto);
        presupuesto = presupuesto.saturating_sub(consumidos);
        leidos += 1;
        for linea in texto.lines() {
            if let Some(evento) = analizar_linea(linea, ahora) {
                eventos.push(evento);
            }
        }
        if anterior { break; }
        if eventos.iter().any(|e| e.fecha < desde) && leidos > 1 {
            // Ya se ha visto algo anterior a la semana en un rotado:
            // no hace falta seguir bajando.
            // (El primero puede traer la semana entera y más.)
            break;
        }
    }
    eventos.sort_by_key(|e| e.fecha);
    let eventos = deduplicar(eventos);
    let hay_mas_antiguo = eventos.iter().any(|e| e.fecha < desde);
    let de_la_semana: Vec<InicioSesion> = eventos.into_iter()
        .filter(|e| e.fecha >= desde).collect();
    let total = de_la_semana.len();
    let truncado = total > MAX_EVENTOS;
    let mostrados: Vec<InicioSesion> = if truncado {
        de_la_semana[total - MAX_EVENTOS..].to_vec()
    } else {
        de_la_semana
    };
    serde_json::json!({
        "ok": true,
        "eventos": mostrados,
        "total": total,
        "truncado": truncado,
        "hay_mas_antiguo": hay_mas_antiguo,
        "desde": desde,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AHORA: i64 = 1797800000; // 2026-12-21 aprox.

    #[test]
    fn aceptado_iso() {
        let e = analizar_linea(
            "2026-12-20T21:51:41.179738+00:00 host sshd-session[603256]: Accepted publickey for ubuntu from 203.0.113.7 port 38050 ssh2: ED25519 SHA256:abc",
            AHORA).unwrap();
        assert_eq!(e.resultado, "correcto");
        assert_eq!(e.usuario, "ubuntu");
        assert_eq!(e.ip, "203.0.113.7");
        assert_eq!(e.metodo, "publickey");
    }

    #[test]
    fn fallido_clasico_y_usuario_invalido() {
        let e = analizar_linea(
            "Dec 20 21:51:41 host sshd[123]: Failed password for invalid user admin from 203.0.113.8 port 22 ssh2",
            AHORA).unwrap();
        assert_eq!(e.resultado, "fallido");
        assert_eq!(e.usuario, "admin");
        assert_eq!(e.metodo, "password (usuario inválido)");
        let e = analizar_linea(
            "Dec 20 21:51:40 host sshd[123]: Invalid user admin from 203.0.113.8 port 22",
            AHORA).unwrap();
        assert_eq!(e.metodo, "usuario inválido");
    }

    #[test]
    fn otras_lineas_no_cuentan() {
        assert!(analizar_linea(
            "2026-12-20T21:51:41+00:00 host sudo: ubuntu : COMMAND=/bin/ls",
            AHORA).is_none());
        assert!(analizar_linea(
            "2026-12-20T21:51:41+00:00 host sshd[1]: Connection closed by 203.0.113.9 port 22",
            AHORA).is_none());
    }

    #[test]
    fn lee_rotados_y_comprimidos_de_la_semana() {
        use std::io::Write;
        let carpeta = std::env::temp_dir()
            .join(format!("farant-ssh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&carpeta);
        std::fs::create_dir_all(&carpeta).unwrap();
        let ahora = chrono::Utc::now().timestamp();
        let iso = |ts: i64| chrono::DateTime::from_timestamp(ts, 0)
            .unwrap().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        // Actual: un correcto de hoy. Rotado .1: un fallido de ayer.
        // Comprimido .2.gz: uno de hace 10 días (fuera de la semana).
        std::fs::write(carpeta.join("auth.log"), format!(
            "{} host sshd[1]: Accepted publickey for ubuntu from 203.0.113.7 port 22 ssh2\n",
            iso(ahora - 3600))).unwrap();
        std::fs::write(carpeta.join("auth.log.1"), format!(
            "{} host sshd[1]: Failed password for root from 203.0.113.8 port 22 ssh2\n",
            iso(ahora - 86400))).unwrap();
        let gz = std::fs::File::create(carpeta.join("auth.log.2.gz")).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(
            gz, flate2::Compression::default());
        write!(encoder,
            "{} host sshd[1]: Accepted password for ubuntu from 203.0.113.7 port 22 ssh2\n",
            iso(ahora - 10 * 86400)).unwrap();
        encoder.finish().unwrap();
        let resultado = inicios_sesion(
            &carpeta.join("auth.log").to_string_lossy());
        assert_eq!(resultado["ok"], true, "{resultado}");
        assert_eq!(resultado["total"], 2);
        assert_eq!(resultado["hay_mas_antiguo"], true);
        let eventos = resultado["eventos"].as_array().unwrap();
        assert_eq!(eventos[0]["resultado"], "fallido");
        assert_eq!(eventos[1]["resultado"], "correcto");
        let _ = std::fs::remove_dir_all(&carpeta);
    }

    #[test]
    fn deduplica_invalido_con_su_fallido() {
        let eventos = vec![
            InicioSesion { fecha: 100, resultado: "fallido".into(),
                usuario: "admin".into(), ip: "203.0.113.8".into(),
                metodo: "usuario inválido".into() },
            InicioSesion { fecha: 101, resultado: "fallido".into(),
                usuario: "admin".into(), ip: "203.0.113.8".into(),
                metodo: "password (usuario inválido)".into() },
        ];
        assert_eq!(deduplicar(eventos).len(), 1);
    }
}
