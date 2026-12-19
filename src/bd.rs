// Recursos de conexión a bases de datos (tasks probar_conexion_bd,
// guardar_recurso_bd, listar_recursos_bd y borrar_recurso_bd).
//
// Las credenciales viven SOLO en el SQLite local del agente (tabla
// recursos_bd): el centro las manda una vez en el task de guardado y
// nunca las recibe de vuelta (listar_recursos_bd no devuelve usuario
// ni contraseña). Nada de esto se escribe en los logs.
//
// Drivers puros en Rust para que el mismo código compile en Linux y
// en Windows (mingw): postgres (síncrono), mysql (síncrono, backend
// de compresión en Rust), tiberius 0.12 con rustls/ring para SQL
// Server (la 0.13 arrastra aws-lc-rs, que no compila bien con mingw)
// y rusqlite para SQLite. La interfaz de tasks no lleva opciones de
// TLS: PostgreSQL y MySQL conectan sin TLS (pensado para la red local
// del servidor monitorizado) y SQL Server cifra con certificado
// autofirmado aceptado (TrustServerCertificate), que es lo habitual
// en instalaciones locales.
use serde_json::{json, Value};
use std::time::Duration;

const TIMEOUT_TOTAL: Duration = Duration::from_secs(8);
const TIMEOUT_CONEXION: Duration = Duration::from_secs(5);

/// Conexión tal como llega en el task. Todos los campos son
/// opcionales en el JSON; la validación de qué hace falta para cada
/// tipo se hace aquí, con errores claros.
#[derive(Clone, Default)]
pub struct ConexionBd {
    pub tipo: String,
    pub nombre: String,
    pub host: String,
    pub puerto: Option<u16>,
    pub usuario: String,
    pub contrasena: String,
    pub base_datos: String,
    pub ruta: String,
}

fn texto(v: &Value, clave: &str) -> String {
    v.get(clave).and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

impl ConexionBd {
    pub fn desde_json(v: &Value) -> Result<Self, String> {
        let tipo_bruto = texto(v, "tipo").to_lowercase();
        let tipo = match tipo_bruto.as_str() {
            "postgresql" | "postgres" => "postgresql",
            "mysql" | "mariadb" => "mysql",
            "sqlserver" | "mssql" | "sql_server" => "sqlserver",
            "sqlite" => "sqlite",
            "" => return Err("falta el tipo de base de datos".into()),
            otro => return Err(format!("tipo de base de datos no soportado: {otro}")),
        }.to_string();
        // Puerto como número o como texto, según lo mande el centro.
        let puerto = match v.get("puerto") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(0) => None,
                Some(p) if p <= 65535 => Some(p as u16),
                _ => return Err("puerto no válido".into()),
            },
            Some(Value::String(s)) => {
                let s = s.trim();
                if s.is_empty() { None }
                else {
                    match s.parse::<u16>() {
                        Ok(0) => None,
                        Ok(p) => Some(p),
                        Err(_) => return Err("puerto no válido".into()),
                    }
                }
            }
            Some(_) => return Err("puerto no válido".into()),
        };
        Ok(ConexionBd {
            tipo,
            nombre: texto(v, "nombre"),
            host: texto(v, "host"),
            puerto,
            usuario: texto(v, "usuario"),
            // La contraseña no se recorta: puede llevar espacios.
            contrasena: v.get("contrasena").and_then(|x| x.as_str())
                .unwrap_or("").to_string(),
            base_datos: texto(v, "base_datos"),
            ruta: texto(v, "ruta"),
        })
    }

    pub fn puerto_efectivo(&self) -> Option<u16> {
        self.puerto.or(match self.tipo.as_str() {
            "postgresql" => Some(5432),
            "mysql" => Some(3306),
            "sqlserver" => Some(1433),
            _ => None,
        })
    }

    fn validar(&self) -> Result<(), String> {
        if self.tipo == "sqlite" {
            if self.ruta.is_empty() {
                return Err("falta la ruta del fichero SQLite".into());
            }
            return Ok(());
        }
        if self.host.is_empty() {
            return Err("falta el host de la base de datos".into());
        }
        if self.usuario.is_empty() {
            return Err("falta el usuario de la base de datos".into());
        }
        Ok(())
    }
}

/// Quita la contraseña de cualquier mensaje de error antes de
/// devolverlo o registrarlo, y recorta mensajes desmedidos.
fn limpiar_error(error: String, contrasena: &str) -> String {
    let mut limpio = error;
    if !contrasena.is_empty() {
        limpio = limpio.replace(contrasena, "***");
    }
    let limpio = limpio.trim().to_string();
    if limpio.chars().count() > 500 {
        format!("{}…", limpio.chars().take(500).collect::<String>())
    } else if limpio.is_empty() {
        "error de conexión sin detalle".into()
    } else {
        limpio
    }
}

fn resultado_ok(bases_datos: Vec<String>) -> Value {
    json!({ "ok": true, "bases_datos": bases_datos })
}

fn resultado_error(error: String, contrasena: &str) -> Value {
    json!({ "ok": false, "bases_datos": [],
            "error": limpiar_error(error, contrasena) })
}

// ---------- Prueba de conexión por tipo ----------

fn probar_postgresql(c: &ConexionBd) -> Result<Vec<String>, String> {
    let mut config = postgres::Config::new();
    config.host(&c.host)
        .port(c.puerto_efectivo().unwrap_or(5432))
        .user(&c.usuario)
        .password(&c.contrasena)
        .dbname(if c.base_datos.is_empty() { "postgres" } else { &c.base_datos })
        .application_name("farant-agent")
        .connect_timeout(TIMEOUT_CONEXION)
        .options("-c statement_timeout=5000");
    let mut cliente = config.connect(postgres::NoTls)
        .map_err(|e| error_postgres(&e))?;
    let filas = cliente.query(
        "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname",
        &[],
    ).map_err(|e| error_postgres(&e))?;
    Ok(filas.iter().map(|f| f.get::<_, String>(0)).collect())
}

fn error_postgres(e: &postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        // Mensaje del servidor (p. ej. password authentication failed),
        // sin el detalle, que podría repetir datos de la conexión.
        format!("PostgreSQL: {}", db.message())
    } else {
        format!("PostgreSQL: {e}")
    }
}

fn probar_mysql(c: &ConexionBd) -> Result<Vec<String>, String> {
    use mysql::prelude::Queryable;
    let mut builder = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(c.host.clone()))
        .tcp_port(c.puerto_efectivo().unwrap_or(3306))
        .user(Some(c.usuario.clone()))
        .pass(Some(c.contrasena.clone()))
        // TCP siempre: por socket local se ignorarían host y puerto.
        .prefer_socket(false)
        .tcp_connect_timeout(Some(TIMEOUT_CONEXION))
        .read_timeout(Some(TIMEOUT_CONEXION))
        .write_timeout(Some(TIMEOUT_CONEXION));
    if !c.base_datos.is_empty() {
        builder = builder.db_name(Some(c.base_datos.clone()));
    }
    let mut conn = mysql::Conn::new(builder)
        .map_err(|e| format!("MySQL: {e}"))?;
    let bases: Vec<String> = conn.query("SHOW DATABASES")
        .map_err(|e| format!("MySQL: {e}"))?;
    Ok(bases)
}

async fn probar_sqlserver(c: &ConexionBd) -> Result<Vec<String>, String> {
    use tokio_util::compat::TokioAsyncWriteCompatExt;
    let mut config = tiberius::Config::new();
    config.host(&c.host);
    config.port(c.puerto_efectivo().unwrap_or(1433));
    if !c.base_datos.is_empty() {
        config.database(&c.base_datos);
    }
    config.authentication(tiberius::AuthMethod::sql_server(&c.usuario, &c.contrasena));
    // Cifrado siempre, aceptando el certificado autofirmado típico de
    // un SQL Server local (TrustServerCertificate).
    config.encryption(tiberius::EncryptionLevel::Required);
    config.trust_cert();
    let tcp = tokio::time::timeout(
        TIMEOUT_CONEXION,
        tokio::net::TcpStream::connect(config.get_addr()),
    ).await
        .map_err(|_| "SQL Server: tiempo de conexión agotado".to_string())?
        .map_err(|e| format!("SQL Server: no se pudo conectar: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let mut cliente = tiberius::Client::connect(config, tcp.compat_write()).await
        .map_err(|e| format!("SQL Server: {e}"))?;
    let flujo = cliente.query(
        "SELECT name FROM sys.databases ORDER BY name", &[],
    ).await.map_err(|e| format!("SQL Server: {e}"))?;
    let filas = flujo.into_first_result().await
        .map_err(|e| format!("SQL Server: {e}"))?;
    let mut bases = Vec::new();
    for fila in filas {
        if let Some(nombre) = fila.get::<&str, _>(0) {
            bases.push(nombre.to_string());
        }
    }
    Ok(bases)
}

fn probar_sqlite(c: &ConexionBd) -> Result<Vec<String>, String> {
    use rusqlite::OpenFlags;
    let ruta = std::path::Path::new(&c.ruta);
    if !ruta.is_file() {
        return Err(format!("SQLite: no existe el fichero {}", c.ruta));
    }
    // Solo lectura: probar no debe crear ni modificar el fichero.
    let bd = rusqlite::Connection::open_with_flags(
        ruta,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| format!("SQLite: {e}"))?;
    bd.busy_timeout(TIMEOUT_CONEXION)
        .map_err(|e| format!("SQLite: {e}"))?;
    // Tocar el esquema obliga a leer la cabecera: un fichero que no es
    // una base de datos SQLite da error aquí, no al abrir.
    bd.query_row("SELECT count(*) FROM sqlite_master", [], |f| f.get::<_, i64>(0))
        .map_err(|e| format!("SQLite: {e}"))?;
    Ok(Vec::new())
}

/// Task probar_conexion_bd: conecta de verdad y lista las bases de
/// datos. Timeout total corto; el resultado nunca lleva la contraseña.
pub async fn probar_conexion(conexion_json: &Value) -> Value {
    let conexion = match ConexionBd::desde_json(conexion_json)
        .and_then(|c| c.validar().map(|_| c)) {
        Ok(c) => c,
        Err(e) => return resultado_error(e, ""),
    };
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    let trabajo = async move {
        match conexion.tipo.as_str() {
            "sqlserver" => probar_sqlserver(&conexion).await,
            _ => {
                // Drivers síncronos: fuera del runtime async para no
                // bloquear el bucle de métricas.
                let c = conexion.clone();
                match tokio::task::spawn_blocking(move || match c.tipo.as_str() {
                    "postgresql" => probar_postgresql(&c),
                    "mysql" => probar_mysql(&c),
                    _ => probar_sqlite(&c),
                }).await {
                    Ok(r) => r,
                    Err(e) => Err(format!("error interno probando la conexión: {e}")),
                }
            }
        }
    };
    match tokio::time::timeout(TIMEOUT_TOTAL, trabajo).await {
        Ok(Ok(bases)) => {
            println!("Task probar_conexion_bd ({tipo}): conexión correcta, {} bases de datos.",
                     bases.len());
            resultado_ok(bases)
        }
        Ok(Err(e)) => {
            eprintln!("Task probar_conexion_bd ({tipo}): falló la conexión.");
            resultado_error(e, &contrasena)
        }
        Err(_) => {
            eprintln!("Task probar_conexion_bd ({tipo}): tiempo agotado.");
            resultado_error(
                "tiempo de espera agotado probando la conexión (8 s)".into(),
                &contrasena)
        }
    }
}

// ---------- Recursos guardados en el SQLite local ----------

pub fn asegurar_tabla_recursos(bd: &rusqlite::Connection) -> Result<(), String> {
    bd.execute_batch(
        "CREATE TABLE IF NOT EXISTS recursos_bd (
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
    ).map_err(|e| format!("no se pudo crear la tabla de recursos: {e}"))
}

fn uuid_valido(id: &str) -> bool {
    // UUID canónico 8-4-4-4-12 en hexadecimal.
    let partes: Vec<&str> = id.split('-').collect();
    partes.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(&partes)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Task guardar_recurso_bd: guarda (o actualiza) el recurso SOLO en
/// el SQLite local del agente, credenciales incluidas.
pub fn guardar_recurso(bd: &rusqlite::Connection, comando: &Value) -> Value {
    let recurso_id = texto(comando, "recurso_id");
    if !uuid_valido(&recurso_id) {
        return json!({ "ok": false, "error": "recurso_id no es un UUID válido" });
    }
    let conexion_json = comando.get("conexion").cloned().unwrap_or(Value::Null);
    let conexion = match ConexionBd::desde_json(&conexion_json)
        .and_then(|c| c.validar().map(|_| c)) {
        Ok(c) => c,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    if let Err(e) = asegurar_tabla_recursos(bd) {
        return json!({ "ok": false, "error": e });
    }
    let nombre = if !conexion.nombre.is_empty() {
        conexion.nombre.clone()
    } else if !conexion.base_datos.is_empty() {
        conexion.base_datos.clone()
    } else if conexion.tipo == "sqlite" {
        conexion.ruta.clone()
    } else {
        conexion.host.clone()
    };
    let ahora = chrono::Utc::now().to_rfc3339();
    let resultado = bd.execute(
        "INSERT INTO recursos_bd
            (id, nombre, tipo, host, puerto, usuario, contrasena,
             base_datos, ruta, creado_en, actualizado_en)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)
         ON CONFLICT(id) DO UPDATE SET
            nombre=excluded.nombre, tipo=excluded.tipo, host=excluded.host,
            puerto=excluded.puerto, usuario=excluded.usuario,
            contrasena=excluded.contrasena, base_datos=excluded.base_datos,
            ruta=excluded.ruta, actualizado_en=excluded.actualizado_en",
        rusqlite::params![
            recurso_id, nombre, conexion.tipo, conexion.host,
            conexion.puerto_efectivo(), conexion.usuario, conexion.contrasena,
            conexion.base_datos, conexion.ruta, ahora,
        ],
    );
    match resultado {
        Ok(_) => {
            println!("Recurso de base de datos {recurso_id} ({}) guardado en el agente.",
                     conexion.tipo);
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false,
            "error": limpiar_error(format!("no se pudo guardar el recurso: {e}"),
                                   &conexion.contrasena) }),
    }
}

/// Task listar_recursos_bd: recursos guardados, SIN usuario ni
/// contraseña (las credenciales no salen del agente).
pub fn listar_recursos(bd: &rusqlite::Connection) -> Value {
    if let Err(e) = asegurar_tabla_recursos(bd) {
        return json!({ "ok": false, "error": e });
    }
    let mut stmt = match bd.prepare(
        "SELECT id, nombre, tipo, base_datos, host, puerto
         FROM recursos_bd ORDER BY nombre, id") {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": format!("{e}") }),
    };
    let filas = stmt.query_map([], |f| {
        Ok(json!({
            "id": f.get::<_, String>(0)?,
            "nombre": f.get::<_, String>(1)?,
            "tipo": f.get::<_, String>(2)?,
            "base_datos": f.get::<_, String>(3)?,
            "host": f.get::<_, String>(4)?,
            "puerto": f.get::<_, Option<u16>>(5)?,
        }))
    });
    match filas {
        Ok(it) => {
            let recursos: Vec<Value> = it.filter_map(|r| r.ok()).collect();
            json!({ "ok": true, "recursos": recursos })
        }
        Err(e) => json!({ "ok": false, "error": format!("{e}") }),
    }
}

/// Task borrar_recurso_bd: elimina el recurso (credenciales
/// incluidas) del SQLite local. Idempotente: si ya no existe,
/// responde ok para que el centro pueda borrar su metadato.
pub fn borrar_recurso(bd: &rusqlite::Connection, comando: &Value) -> Value {
    let recurso_id = texto(comando, "recurso_id");
    if !uuid_valido(&recurso_id) {
        return json!({ "ok": false, "error": "recurso_id no es un UUID válido" });
    }
    if let Err(e) = asegurar_tabla_recursos(bd) {
        return json!({ "ok": false, "error": e });
    }
    match bd.execute("DELETE FROM recursos_bd WHERE id=?1", rusqlite::params![recurso_id]) {
        Ok(_) => {
            println!("Recurso de base de datos {recurso_id} borrado en el agente.");
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false,
            "error": format!("no se pudo borrar el recurso: {e}") }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bd_memoria() -> rusqlite::Connection {
        rusqlite::Connection::open_in_memory().unwrap()
    }

    #[test]
    fn guardar_y_listar_sin_credenciales() {
        let bd = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "postgresql", "nombre": "Principal",
                          "host": "127.0.0.1", "puerto": 5432,
                          "usuario": "farant", "contrasena": "secreto123",
                          "base_datos": "app" }
        }));
        assert_eq!(r, json!({ "ok": true }));
        let lista = listar_recursos(&bd);
        assert_eq!(lista["ok"], true);
        assert_eq!(lista["recursos"][0]["id"], id);
        assert_eq!(lista["recursos"][0]["nombre"], "Principal");
        assert_eq!(lista["recursos"][0]["tipo"], "postgresql");
        assert_eq!(lista["recursos"][0]["base_datos"], "app");
        assert_eq!(lista["recursos"][0]["host"], "127.0.0.1");
        assert_eq!(lista["recursos"][0]["puerto"], 5432);
        let texto = lista.to_string();
        assert!(!texto.contains("secreto123"), "la contraseña no debe salir");
        assert!(!texto.contains("farant"), "el usuario no debe salir");
        // Actualizar el mismo recurso no duplica.
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "mysql", "nombre": "Principal 2",
                          "host": "db.local", "usuario": "root",
                          "contrasena": "otra", "base_datos": "tienda" }
        }));
        assert_eq!(r["ok"], true);
        let lista = listar_recursos(&bd);
        assert_eq!(lista["recursos"].as_array().unwrap().len(), 1);
        assert_eq!(lista["recursos"][0]["tipo"], "mysql");
        assert_eq!(lista["recursos"][0]["puerto"], 3306);
    }

    #[test]
    fn guardar_rechaza_uuid_invalido_y_tipo_desconocido() {
        let bd = bd_memoria();
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": "no-es-uuid",
            "conexion": { "tipo": "postgresql", "host": "h", "usuario": "u" }
        }));
        assert_eq!(r["ok"], false);
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": "123e4567-e89b-12d3-a456-426614174000",
            "conexion": { "tipo": "oracle", "host": "h", "usuario": "u" }
        }));
        assert_eq!(r["ok"], false);
    }

    #[tokio::test]
    async fn probar_sqlite_fichero_real_y_ausente() {
        let ruta = std::env::temp_dir()
            .join(format!("farant-test-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch("CREATE TABLE t (id INTEGER);").unwrap();
        }
        let r = probar_conexion(&json!({
            "tipo": "sqlite", "ruta": ruta.to_string_lossy()
        })).await;
        assert_eq!(r, json!({ "ok": true, "bases_datos": [] }));
        let r = probar_conexion(&json!({
            "tipo": "sqlite", "ruta": "/no/existe/nada.sqlite"
        })).await;
        assert_eq!(r["ok"], false);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn probar_postgresql_sin_servidor_error_sin_contrasena() {
        // Puerto cerrado: error claro y sin filtrar la contraseña.
        let r = probar_conexion(&json!({
            "tipo": "postgresql", "host": "127.0.0.1", "puerto": 59999,
            "usuario": "farant", "contrasena": "secreto123"
        })).await;
        assert_eq!(r["ok"], false);
        assert!(!r.to_string().contains("secreto123"));
    }

    // Pruebas contra servidores reales, solo si se lanzan a mano con
    // --ignored y las variables de entorno de cada motor:
    // FARANT_TEST_PG_HOST/PUERTO/USUARIO/CONTRASENA, idem MYSQL y
    // SQLSERVER. Sin variables, se saltan.
    fn conexion_desde_entorno(prefijo: &str, tipo: &str) -> Option<Value> {
        let contrasena = std::env::var(format!("{prefijo}_CONTRASENA")).ok()?;
        Some(json!({
            "tipo": tipo,
            "host": std::env::var(format!("{prefijo}_HOST"))
                .unwrap_or_else(|_| "127.0.0.1".into()),
            "puerto": std::env::var(format!("{prefijo}_PUERTO")).ok()
                .and_then(|p| p.parse::<u16>().ok()),
            "usuario": std::env::var(format!("{prefijo}_USUARIO"))
                .unwrap_or_default(),
            "contrasena": contrasena,
        }))
    }

    #[tokio::test]
    #[ignore]
    async fn probar_postgresql_real() {
        let Some(c) = conexion_desde_entorno("FARANT_TEST_PG", "postgresql")
            else { return };
        let r = probar_conexion(&c).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert!(r["bases_datos"].as_array().unwrap()
            .iter().any(|b| b == "postgres"));
    }

    #[tokio::test]
    #[ignore]
    async fn probar_mysql_real() {
        let Some(c) = conexion_desde_entorno("FARANT_TEST_MYSQL", "mysql")
            else { return };
        let r = probar_conexion(&c).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert!(!r["bases_datos"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn probar_sqlserver_real() {
        let Some(c) = conexion_desde_entorno("FARANT_TEST_SQLSERVER", "sqlserver")
            else { return };
        let r = probar_conexion(&c).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert!(r["bases_datos"].as_array().unwrap()
            .iter().any(|b| b == "master"));
    }
    #[test]
    fn borrar_recurso_es_idempotente() {
        let bd = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Local", "ruta": "/tmp/x.db" }
        }));
        assert_eq!(r["ok"], true, "{r}");
        let r = borrar_recurso(&bd, &json!({ "recurso_id": id }));
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(listar_recursos(&bd)["recursos"].as_array().unwrap().len(), 0);
        // Borrar otra vez no falla.
        let r = borrar_recurso(&bd, &json!({ "recurso_id": id }));
        assert_eq!(r["ok"], true, "{r}");
        let r = borrar_recurso(&bd, &json!({ "recurso_id": "no-es-uuid" }));
        assert_eq!(r["ok"], false);
    }
}
