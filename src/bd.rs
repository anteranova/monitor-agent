// Recursos de conexión a bases de datos (tasks probar_conexion_bd,
// guardar_recurso_bd, listar_recursos_bd, borrar_recurso_bd,
// listar_tablas_bd, consultar_tabla_bd, esquema_bd y
// actualizar_fila_bd).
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
/// Filas por página en consultar_tabla_bd (fijo, lo fija el agente).
const POR_PAGINA: u64 = 100;
/// Límites de esquema_bd: se pide una fila más que el límite en cada
/// consulta de catálogo y, si se supera, se responde un error claro
/// en vez de devolver un esquema truncado en silencio.
const MAX_TABLAS_ESQUEMA: usize = 2_000;
const MAX_COLUMNAS_ESQUEMA: usize = 50_000;
const MAX_RELACIONES_ESQUEMA: usize = 20_000;
/// Etiquetas enum leídas de pg_enum en esquema_bd (mismo criterio:
/// error claro en vez de truncar en silencio).
const MAX_VALORES_ENUM: usize = 50_000;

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

fn conectar_postgresql(c: &ConexionBd) -> Result<postgres::Client, String> {
    conectar_postgresql_modo(c, true)
}

/// Conexión de escritura: SOLO para actualizar_fila_bd. El resto de
/// tasks abren la sesión en solo lectura.
fn conectar_postgresql_escritura(c: &ConexionBd) -> Result<postgres::Client, String> {
    conectar_postgresql_modo(c, false)
}

fn conectar_postgresql_modo(c: &ConexionBd, solo_lectura: bool)
    -> Result<postgres::Client, String>
{
    let mut config = postgres::Config::new();
    config.host(&c.host)
        .port(c.puerto_efectivo().unwrap_or(5432))
        .user(&c.usuario)
        .password(&c.contrasena)
        .dbname(if c.base_datos.is_empty() { "postgres" } else { &c.base_datos })
        .application_name("farant-agent")
        .connect_timeout(TIMEOUT_CONEXION)
        // Límite de tiempo por sentencia y, salvo en
        // actualizar_fila_bd, sesión en solo lectura.
        .options(if solo_lectura {
            "-c statement_timeout=5000 -c default_transaction_read_only=on"
        } else {
            "-c statement_timeout=5000"
        });
    config.connect(postgres::NoTls).map_err(|e| error_postgres(&e))
}

fn probar_postgresql(c: &ConexionBd) -> Result<Vec<String>, String> {
    let mut cliente = conectar_postgresql(c)?;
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

fn conectar_mysql(c: &ConexionBd) -> Result<mysql::Conn, String> {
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
    // Límite de tiempo por sentencia, según el motor: MySQL usa
    // MAX_EXECUTION_TIME (ms) y MariaDB max_statement_time (s).
    // Se intentan los dos y se ignora el que no exista.
    use mysql::prelude::Queryable;
    let _ = conn.query_drop("SET SESSION MAX_EXECUTION_TIME=5000");
    let _ = conn.query_drop("SET SESSION max_statement_time=5");
    Ok(conn)
}

fn probar_mysql(c: &ConexionBd) -> Result<Vec<String>, String> {
    use mysql::prelude::Queryable;
    let mut conn = conectar_mysql(c)?;
    let bases: Vec<String> = conn.query("SHOW DATABASES")
        .map_err(|e| format!("MySQL: {e}"))?;
    Ok(bases)
}

type ClienteSqlServer =
    tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>>;

async fn conectar_sqlserver(c: &ConexionBd) -> Result<ClienteSqlServer, String> {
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
    // No esperar bloqueos más de 5 s (el timeout total del task
    // cubre el resto).
    let _ = cliente.execute("SET LOCK_TIMEOUT 5000", &[]).await;
    Ok(cliente)
}

/// Consulta de solo lectura en SQL Server con parámetros @P1, @P2…
async fn consultar_sqlserver(
    cliente: &mut ClienteSqlServer,
    sql: &str,
    parametros: &[&dyn tiberius::ToSql],
) -> Result<Vec<tiberius::Row>, String> {
    let flujo = cliente.query(sql, parametros).await
        .map_err(|e| format!("SQL Server: {e}"))?;
    flujo.into_first_result().await
        .map_err(|e| format!("SQL Server: {e}"))
}

async fn probar_sqlserver(c: &ConexionBd) -> Result<Vec<String>, String> {
    let mut cliente = conectar_sqlserver(c).await?;
    let filas = consultar_sqlserver(
        &mut cliente, "SELECT name FROM sys.databases ORDER BY name", &[],
    ).await?;
    let mut bases = Vec::new();
    for fila in filas {
        if let Some(nombre) = fila.get::<&str, _>(0) {
            bases.push(nombre.to_string());
        }
    }
    Ok(bases)
}

fn abrir_sqlite(c: &ConexionBd) -> Result<rusqlite::Connection, String> {
    use rusqlite::OpenFlags;
    let ruta = std::path::Path::new(&c.ruta);
    if !ruta.is_file() {
        return Err(format!("SQLite: no existe el fichero {}", c.ruta));
    }
    // Solo lectura: ni probar ni consultar deben crear ni modificar
    // el fichero del cliente.
    let bd = rusqlite::Connection::open_with_flags(
        ruta,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| format!("SQLite: {e}"))?;
    bd.busy_timeout(TIMEOUT_CONEXION)
        .map_err(|e| format!("SQLite: {e}"))?;
    Ok(bd)
}

/// Apertura de escritura: SOLO para actualizar_fila_bd. Sin
/// SQLITE_OPEN_CREATE: el fichero debe existir ya, como en lectura.
/// Las claves foráneas se activan para que un UPDATE no pueda dejar
/// referencias rotas (el resto de motores las impone siempre).
fn abrir_sqlite_escritura(c: &ConexionBd) -> Result<rusqlite::Connection, String> {
    use rusqlite::OpenFlags;
    let ruta = std::path::Path::new(&c.ruta);
    if !ruta.is_file() {
        return Err(format!("SQLite: no existe el fichero {}", c.ruta));
    }
    let bd = rusqlite::Connection::open_with_flags(
        ruta,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| format!("SQLite: {e}"))?;
    bd.busy_timeout(TIMEOUT_CONEXION)
        .map_err(|e| format!("SQLite: {e}"))?;
    bd.execute_batch("PRAGMA foreign_keys=ON;")
        .map_err(|e| format!("SQLite: {e}"))?;
    Ok(bd)
}

fn probar_sqlite(c: &ConexionBd) -> Result<Vec<String>, String> {
    let bd = abrir_sqlite(c)?;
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
    // Sus queries programadas se van con el recurso: sin él solo
    // darían error en cada ciclo.
    let _ = bd.execute(
        "DELETE FROM consultas_bd_programadas WHERE recurso_id=?1",
        rusqlite::params![recurso_id]);
    match bd.execute("DELETE FROM recursos_bd WHERE id=?1", rusqlite::params![recurso_id]) {
        Ok(_) => {
            println!("Recurso de base de datos {recurso_id} borrado en el agente.");
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false,
            "error": format!("no se pudo borrar el recurso: {e}") }),
    }
}

// ---------- Listar tablas, consultar, esquema y actualizar fila ----------
//
// Tasks listar_tablas_bd {recurso_id}, consultar_tabla_bd
// {recurso_id, tabla, esquema, pagina, orden_columna,
// orden_direccion, filtro_columna?, filtro_valor?}, esquema_bd
// {recurso_id} y actualizar_fila_bd {recurso_id, tabla, esquema,
// clave:{col:valor}, cambios:{col:valor}}. La conexión se carga
// del recurso guardado en el SQLite local (las credenciales nunca
// viajan en estos tasks ni en las respuestas).
//
// esquema_bd devuelve, en una sola respuesta, las mismas tablas y
// vistas que listar_tablas_bd con todas sus columnas (tipo, nullable,
// clave primaria y valores_enum: las etiquetas del enum real en
// PostgreSQL, las del enum(...) en MySQL/MariaDB y las de un
// CHECK(col IN (...)) en SQLite/SQL Server; vacío si la columna no
// es enum) y las relaciones de clave foránea reales (una fila por
// par de columnas en las compuestas), leídas de los catálogos de
// cada motor. El esquema va como null en SQLite (no tiene esquemas)
// y el nombre de la relación como null en SQLite (sus claves
// foráneas no tienen nombre); en MySQL/MariaDB el esquema es la base
// de datos, igual que en listar_tablas_bd.
//
// Seguridad: tabla y columnas (orden, filtro, clave y cambios) se
// validan contra el catálogo real de la base de datos
// (information_schema / sys / sqlite_master) y solo entonces se
// citan como identificadores según el dialecto; la dirección es
// asc/desc, LIMIT/OFFSET son enteros validados y los valores viajan
// SIEMPRE como parámetros enlazados, nunca interpolados (null es
// IS NULL / SET NULL, sin parámetro). Nunca se interpola texto libre
// del task en el SQL. Salvo actualizar_fila_bd todo es SELECT
// (PostgreSQL además abre la sesión en solo lectura y SQLite abre el
// fichero en solo lectura); actualizar_fila_bd abre conexión de
// escritura solo para ese task. Mismos timeouts que la prueba de
// conexión y errores sin contraseña (limpiar_error).

#[derive(Clone)]
struct TablaBd {
    nombre: String,
    esquema: String,
    /// "tabla" o "vista" (para esquema_bd; listar_tablas_bd no lo
    /// devuelve).
    tipo: String,
}

/// "tabla"/"vista" a partir del tipo que da cada catálogo
/// (BASE TABLE/VIEW, U/V, table/view).
fn tipo_tabla(tipo_catalogo: &str) -> String {
    // En SQL Server sys.objects.type es char(2): «U » / «V ».
    match tipo_catalogo.trim() {
        "VIEW" | "V" | "view" => "vista".to_string(),
        _ => "tabla".to_string(),
    }
}

struct ColumnaEsquema {
    nombre: String,
    tipo: String,
    nullable: bool,
    clave_primaria: bool,
    /// Etiquetas del enum si la columna lo es; vacío en caso
    /// contrario (ver la cabecera de la sección).
    valores_enum: Vec<String>,
}

struct TablaEsquema {
    nombre: String,
    esquema: Option<String>,
    tipo: String,
    columnas: Vec<ColumnaEsquema>,
}

struct RelacionBd {
    nombre: Option<String>,
    tabla_origen: String,
    esquema_origen: Option<String>,
    columna_origen: String,
    tabla_destino: String,
    esquema_destino: Option<String>,
    columna_destino: String,
}

struct EsquemaBd {
    tablas: Vec<TablaEsquema>,
    relaciones: Vec<RelacionBd>,
}

fn esquema_opcional(esquema: &str) -> Option<String> {
    if esquema.is_empty() { None } else { Some(esquema.to_string()) }
}

fn comprobar_limite(cantidad: usize, maximo: usize, que: &str) -> Result<(), String> {
    if cantidad > maximo {
        Err(format!(
            "el esquema supera el límite de {maximo} {que}; \
             no se devuelve un esquema truncado"))
    } else {
        Ok(())
    }
}

/// Monta el esquema a partir de las tablas del catálogo, las
/// columnas de todas ellas (esquema, tabla, columna, en orden de
/// catálogo) y las relaciones. Una columna o una relación cuyo
/// origen no esté entre las tablas listadas es un error explícito
/// (el esquema pudo cambiar entre consultas), nunca un descarte en
/// silencio; el destino de una relación sí puede quedar fuera de la
/// lista (p. ej. una clave foránea de MySQL a otra base de datos).
fn montar_esquema(
    tablas: Vec<TablaBd>,
    columnas: Vec<(String, String, ColumnaEsquema)>,
    relaciones: Vec<RelacionBd>,
) -> Result<EsquemaBd, String> {
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    comprobar_limite(columnas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    let mut indice: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::with_capacity(tablas.len());
    let mut montadas: Vec<TablaEsquema> = Vec::with_capacity(tablas.len());
    for tabla in tablas {
        let clave = (tabla.esquema.clone(), tabla.nombre.clone());
        if indice.insert(clave, montadas.len()).is_some() {
            return Err(format!(
                "la tabla «{}» aparece dos veces en el catálogo; \
                 el esquema pudo cambiar durante la lectura, reinténtalo",
                tabla.nombre));
        }
        montadas.push(TablaEsquema {
            nombre: tabla.nombre,
            esquema: esquema_opcional(&tabla.esquema),
            tipo: tabla.tipo,
            columnas: Vec::new(),
        });
    }
    for (esquema, tabla, columna) in columnas {
        let Some(&i) = indice.get(&(esquema.clone(), tabla.clone())) else {
            return Err(format!(
                "la columna «{tabla}.{}» pertenece a una tabla no listada; \
                 el esquema pudo cambiar durante la lectura, reinténtalo",
                columna.nombre));
        };
        montadas[i].columnas.push(columna);
    }
    for relacion in &relaciones {
        let esquema = relacion.esquema_origen.clone().unwrap_or_default();
        if !indice.contains_key(&(esquema, relacion.tabla_origen.clone())) {
            return Err(format!(
                "una relación parte de la tabla no listada «{}»; \
                 el esquema pudo cambiar durante la lectura, reinténtalo",
                relacion.tabla_origen));
        }
    }
    Ok(EsquemaBd { tablas: montadas, relaciones })
}

#[derive(Clone)]
struct ColumnaBd {
    nombre: String,
    /// Tipo para mostrar (p. ej. "character varying(255)").
    tipo: String,
    /// Tipo base en minúsculas para decidir conversión y ordenación.
    tipo_base: String,
    clave_primaria: bool,
    /// Columna generada/calculada: se puede leer y filtrar, pero no
    /// aparece en los cambios de actualizar_fila_bd.
    generada: bool,
    /// Etiquetas del enum si la columna lo es; vacío en caso
    /// contrario (mismo criterio que en esquema_bd).
    valores_enum: Vec<String>,
    /// PostgreSQL: tipo SQL al que castear un parámetro de texto
    /// ($1::text::numeric, $1::text::"esquema"."enum"…). Vacío en el resto de
    /// motores, que convierten el parámetro según la columna.
    tipo_cast: String,
}

impl ColumnaBd {
    fn nueva(nombre: String, tipo: String, tipo_base: String) -> Self {
        ColumnaBd {
            nombre, tipo, tipo_base,
            clave_primaria: false,
            generada: false,
            valores_enum: Vec::new(),
            tipo_cast: String::new(),
        }
    }
}

struct ResultadoConsulta {
    columnas: Vec<ColumnaBd>,
    filas: Vec<Vec<Value>>,
    total: u64,
}

/// Parámetros ya validados del task consultar_tabla_bd.
#[derive(Clone)]
pub struct ConsultaTabla {
    tabla: String,
    esquema: String,
    pagina: u64,
    orden_columna: Option<String>,
    orden_direccion: String,
    /// Filtro de igualdad opcional (columna, valor JSON escalar o
    /// null para IS NULL). La columna se valida contra el catálogo.
    filtro: Option<(String, Value)>,
}

/// Parámetros ya validados del task actualizar_fila_bd.
#[derive(Clone)]
pub struct ActualizacionFila {
    tabla: String,
    esquema: String,
    /// Parejas columna=valor que identifican la fila (WHERE). No
    /// vacía; si la tabla tiene clave primaria debe incluirla entera.
    clave: Vec<(String, Value)>,
    /// Parejas columna=valor a escribir (SET). No vacía.
    cambios: Vec<(String, Value)>,
}

/// Texto exacto sin recortar: los nombres de tabla/columna pueden
/// llevar espacios y deben coincidir tal cual con el catálogo.
fn texto_exacto(v: &Value, clave: &str) -> String {
    v.get(clave).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn pagina_desde_json(comando: &Value) -> Result<u64, String> {
    let pagina = match comando.get("pagina") {
        None | Some(Value::Null) => 1,
        Some(Value::Number(n)) => n.as_u64()
            .ok_or_else(|| "la página debe ser un entero desde 1".to_string())?,
        Some(Value::String(s)) => s.trim().parse::<u64>()
            .map_err(|_| "la página debe ser un entero desde 1".to_string())?,
        Some(_) => return Err("la página debe ser un entero desde 1".into()),
    };
    if pagina == 0 {
        return Err("la página debe ser un entero desde 1".into());
    }
    if pagina > 1_000_000_000 {
        return Err("la página es demasiado grande".into());
    }
    Ok(pagina)
}

/// Valida los parámetros del task consultar_tabla_bd (sin tocar la
/// base de datos: tabla y columna se validan luego contra el
/// catálogo real).
pub fn consulta_desde_json(comando: &Value) -> Result<ConsultaTabla, String> {
    let tabla = texto_exacto(comando, "tabla");
    if tabla.is_empty() {
        return Err("falta el nombre de la tabla".into());
    }
    let orden_columna = texto_exacto(comando, "orden_columna");
    let direccion = texto(comando, "orden_direccion").to_lowercase();
    let orden_direccion = match direccion.as_str() {
        "" | "asc" => "asc",
        "desc" => "desc",
        _ => return Err("la dirección de ordenación debe ser asc o desc".into()),
    }.to_string();
    // Filtro opcional: columna y valor van juntos. El valor puede ser
    // null (IS NULL), pero tiene que venir en el task para no
    // confundir «sin filtro» con «filtrar por nulo».
    let filtro_columna = texto_exacto(comando, "filtro_columna");
    let filtro = if filtro_columna.is_empty() {
        if comando.get("filtro_valor").is_some_and(|v| !v.is_null()) {
            return Err("filtro_valor sin filtro_columna: indica también \
                        la columna del filtro".into());
        }
        None
    } else {
        let valor = comando.get("filtro_valor").cloned()
            .ok_or_else(|| "falta filtro_valor para el filtro".to_string())?;
        match valor {
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
            _ => return Err("filtro_valor debe ser texto, número, \
                             booleano o null".into()),
        }
        Some((filtro_columna, valor))
    };
    Ok(ConsultaTabla {
        tabla,
        esquema: texto_exacto(comando, "esquema"),
        pagina: pagina_desde_json(comando)?,
        orden_columna: if orden_columna.is_empty() { None } else { Some(orden_columna) },
        orden_direccion,
        filtro,
    })
}

/// Parejas columna=valor de un objeto del task (clave/cambios de
/// actualizar_fila_bd). Debe ser un objeto no vacío con nombres de
/// columna no vacíos; que existan se valida contra el catálogo.
fn pares_desde_json(comando: &Value, campo: &str)
    -> Result<Vec<(String, Value)>, String>
{
    let objeto = comando.get(campo).and_then(|v| v.as_object())
        .ok_or_else(|| format!("«{campo}» debe ser un objeto de columna=valor"))?;
    if objeto.is_empty() {
        return Err(format!("«{campo}» no puede estar vacío"));
    }
    let mut pares = Vec::with_capacity(objeto.len());
    for (columna, valor) in objeto {
        if columna.is_empty() {
            return Err(format!("«{campo}» contiene un nombre de columna vacío"));
        }
        pares.push((columna.clone(), valor.clone()));
    }
    Ok(pares)
}

/// Valida los parámetros del task actualizar_fila_bd (sin tocar la
/// base de datos: tabla y columnas se validan luego contra el
/// catálogo real).
pub fn actualizacion_desde_json(comando: &Value)
    -> Result<ActualizacionFila, String>
{
    let tabla = texto_exacto(comando, "tabla");
    if tabla.is_empty() {
        return Err("falta el nombre de la tabla".into());
    }
    Ok(ActualizacionFila {
        tabla,
        esquema: texto_exacto(comando, "esquema"),
        clave: pares_desde_json(comando, "clave")?,
        cambios: pares_desde_json(comando, "cambios")?,
    })
}

/// Carga la conexión guardada de un recurso desde el SQLite local.
/// Error claro (y sin credenciales) si el recurso no existe.
pub fn cargar_recurso(bd: &rusqlite::Connection, comando: &Value) -> Result<ConexionBd, String> {
    use rusqlite::OptionalExtension;
    let recurso_id = texto(comando, "recurso_id");
    if !uuid_valido(&recurso_id) {
        return Err("recurso_id no es un UUID válido".into());
    }
    asegurar_tabla_recursos(bd)?;
    let fila = bd.query_row(
        "SELECT nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta
         FROM recursos_bd WHERE id=?1",
        rusqlite::params![recurso_id],
        |f| Ok((
            f.get::<_, String>(0)?, f.get::<_, String>(1)?,
            f.get::<_, String>(2)?, f.get::<_, Option<i64>>(3)?,
            f.get::<_, String>(4)?, f.get::<_, String>(5)?,
            f.get::<_, String>(6)?, f.get::<_, String>(7)?,
        )),
    ).optional().map_err(|e| format!("no se pudo leer el recurso: {e}"))?;
    let (nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta) =
        fila.ok_or_else(|| format!(
            "no existe ningún recurso de base de datos con id {recurso_id} en el agente"))?;
    let conexion = ConexionBd {
        tipo, nombre, host,
        puerto: puerto.and_then(|p| u16::try_from(p).ok()),
        usuario, contrasena, base_datos, ruta,
    };
    conexion.validar().map(|_| conexion)
}

pub fn respuesta_error_listar(error: String) -> Value {
    json!({ "ok": false, "tablas": [], "error": error })
}

pub fn respuesta_error_esquema(error: String) -> Value {
    json!({ "ok": false, "tablas": [], "relaciones": [], "error": error })
}

fn respuesta_error_consultar_pagina(pagina: u64, error: String) -> Value {
    json!({ "ok": false, "columnas": [], "filas": [], "total": 0,
            "pagina": pagina, "por_pagina": POR_PAGINA, "error": error })
}

pub fn respuesta_error_consultar(comando: &Value, error: String) -> Value {
    respuesta_error_consultar_pagina(pagina_desde_json(comando).unwrap_or(1), error)
}

/// Cita un identificador según el dialecto. Solo se llama con
/// nombres ya validados contra el catálogo, pero aun así se escapa
/// el carácter de cierre por si el nombre real lo contiene.
fn citar_identificador(tipo: &str, nombre: &str) -> String {
    match tipo {
        "mysql" => format!("`{}`", nombre.replace('`', "``")),
        "sqlserver" => format!("[{}]", nombre.replace(']', "]]")),
        _ => format!("\"{}\"", nombre.replace('"', "\"\"")),
    }
}

fn nombre_cualificado(tipo: &str, tabla: &TablaBd) -> String {
    if tabla.esquema.is_empty() {
        citar_identificador(tipo, &tabla.nombre)
    } else {
        format!("{}.{}", citar_identificador(tipo, &tabla.esquema),
                citar_identificador(tipo, &tabla.nombre))
    }
}

/// Resuelve la tabla pedida contra la lista real del catálogo.
/// Sin esquema se acepta si el nombre es único; con esquema debe
/// coincidir la pareja exacta. En SQLite el esquema es "" (se acepta
/// también "main", que es como se llama internamente).
fn resolver_tabla(tipo: &str, tablas: &[TablaBd], esquema: &str, tabla: &str)
    -> Result<TablaBd, String>
{
    let esquema = if tipo == "sqlite" && esquema == "main" { "" } else { esquema };
    let candidatas: Vec<&TablaBd> = tablas.iter()
        .filter(|t| t.nombre == tabla
            && (esquema.is_empty() || t.esquema == esquema))
        .collect();
    match candidatas.len() {
        1 => Ok(candidatas[0].clone()),
        0 => Err(if esquema.is_empty() {
            format!("la tabla «{tabla}» no existe en la base de datos del recurso")
        } else {
            format!("la tabla «{esquema}.{tabla}» no existe en la base de datos del recurso")
        }),
        _ => Err(format!(
            "hay varias tablas llamadas «{tabla}» en esquemas distintos; indica el esquema")),
    }
}

/// Valida la columna de orden contra las columnas reales.
fn validar_orden(columnas: &[ColumnaBd], consulta: &ConsultaTabla)
    -> Result<Option<String>, String>
{
    match &consulta.orden_columna {
        None => Ok(None),
        Some(nombre) if columnas.iter().any(|c| &c.nombre == nombre) => {
            Ok(Some(nombre.clone()))
        }
        Some(nombre) => Err(format!(
            "la columna de ordenación «{nombre}» no existe en la tabla")),
    }
}

/// Tipos por los que no se puede ordenar (o no tiene sentido) en
/// cada motor: se evitan como orden por defecto para que la
/// paginación no falle con tablas que empiezan por una de ellas.
fn columna_ordenable(tipo: &str, tipo_base: &str) -> bool {
    match tipo {
        "postgresql" => !matches!(tipo_base, "json" | "xml"),
        "mysql" => !matches!(tipo_base,
            "geometry" | "point" | "linestring" | "polygon" | "multipoint"
            | "multilinestring" | "multipolygon" | "geometrycollection"),
        "sqlserver" => !matches!(tipo_base,
            "xml" | "text" | "ntext" | "image" | "geography" | "geometry"
            | "hierarchyid" | "sql_variant" | "cursor" | "table"),
        _ => true,
    }
}

/// Cláusula ORDER BY: la columna pedida o, por defecto, la primera
/// ordenable (orden estable para paginar). Como desempate se añade
/// la primera columna ordenable si no es ya la principal.
fn clausula_orden(tipo: &str, columnas: &[ColumnaBd],
                  orden_explicito: &Option<String>, direccion: &str) -> String {
    let primera = columnas.iter()
        .find(|c| columna_ordenable(tipo, &c.tipo_base))
        .map(|c| c.nombre.clone());
    let principal = orden_explicito.clone().or_else(|| primera.clone());
    let Some(principal) = principal else { return String::new() };
    let direccion_sql = if direccion == "desc" { "DESC" } else { "ASC" };
    let mut clausula = format!(" ORDER BY {} {direccion_sql}",
                               citar_identificador(tipo, &principal));
    if let Some(primera) = primera {
        if primera != principal {
            clausula.push_str(&format!(", {} ASC",
                                       citar_identificador(tipo, &primera)));
        }
    }
    clausula
}

// ---------- Valores enum de una columna ----------
//
// PostgreSQL los da el catálogo (pg_enum). En el resto hay que
// parsearlos de la definición: enum('a','b') de MySQL/MariaDB y
// CHECK(col IN ('a','b')) de SQLite/SQL Server. Los parsers trabajan
// sobre Vec<char> y solo aceptan listas de literales de cadena: si
// la definición no encaja exactamente, la columna queda sin enum
// (valores_enum vacío) en vez de inventar valores.

fn saltar_espacios(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() { i += 1; }
    i
}

/// ¿La palabra (sin distinguir mayúsculas) está en `i` con límites de
/// palabra a ambos lados?
fn palabra_en(chars: &[char], i: usize, palabra: &str) -> bool {
    let letras: Vec<char> = palabra.chars().collect();
    if i + letras.len() > chars.len() { return false; }
    let es_letra = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    if i > 0 && es_letra(chars[i - 1]) { return false; }
    if i + letras.len() < chars.len() && es_letra(chars[i + letras.len()]) {
        return false;
    }
    chars[i..i + letras.len()].iter().zip(&letras)
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Literal de cadena SQL en `i` (comilla simple, '' escapada; con
/// `backslash`, también \' y \\ al estilo MySQL). Devuelve el valor
/// y la posición tras la comilla de cierre.
fn leer_literal(chars: &[char], i: usize, backslash: bool)
    -> Option<(String, usize)>
{
    if chars.get(i) != Some(&'\'') { return None; }
    let mut valor = String::new();
    let mut j = i + 1;
    while j < chars.len() {
        match chars[j] {
            '\'' if chars.get(j + 1) == Some(&'\'') => {
                valor.push('\'');
                j += 2;
            }
            '\'' => return Some((valor, j + 1)),
            '\\' if backslash && j + 1 < chars.len() => {
                valor.push(match chars[j + 1] {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    '0' => '\0',
                    otro => otro,
                });
                j += 2;
            }
            c => {
                valor.push(c);
                j += 1;
            }
        }
    }
    None
}

/// Identificador en `i`: citado con "...", `...` o [...] (con el
/// cierre duplicado como escape) o nombre simple. Devuelve el nombre
/// sin citar y la posición siguiente.
fn leer_identificador(chars: &[char], i: usize) -> Option<(String, usize)> {
    let (cierre, mut j) = match chars.get(i) {
        Some('"') => ('"', i + 1),
        Some('`') => ('`', i + 1),
        Some('[') => (']', i + 1),
        Some(c) if c.is_alphabetic() || *c == '_' => {
            let mut nombre = String::new();
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_alphanumeric() || chars[j] == '_' || chars[j] == '$') {
                nombre.push(chars[j]);
                j += 1;
            }
            return Some((nombre, j));
        }
        _ => return None,
    };
    let mut nombre = String::new();
    while j < chars.len() {
        if chars[j] == cierre {
            if chars.get(j + 1) == Some(&cierre) {
                nombre.push(cierre);
                j += 2;
            } else {
                return Some((nombre, j + 1));
            }
        } else {
            nombre.push(chars[j]);
            j += 1;
        }
    }
    None
}

/// Lista ('a','b',…) tras un IN ya localizado: `i` apunta justo
/// después de la palabra IN. Solo literales de cadena (con prefijo N
/// opcional, estilo SQL Server); cualquier otra cosa no es un enum.
fn lista_tras_in(chars: &[char], i: usize) -> Option<(Vec<String>, usize)> {
    let mut j = saltar_espacios(chars, i);
    if chars.get(j) != Some(&'(') { return None; }
    j += 1;
    let mut valores = Vec::new();
    loop {
        j = saltar_espacios(chars, j);
        // Prefijo N de literal nacional (SQL Server).
        if matches!(chars.get(j), Some('N') | Some('n'))
            && chars.get(j + 1) == Some(&'\'') {
            j += 1;
        }
        let (valor, siguiente) = leer_literal(chars, j, false)?;
        valores.push(valor);
        j = saltar_espacios(chars, siguiente);
        match chars.get(j) {
            Some(',') => { j += 1; }
            Some(')') => return Some((valores, j + 1)),
            _ => return None,
        }
    }
}

/// Intersección de dos listas de valores permitidos (varios CHECK
/// sobre la misma columna se cumplen a la vez), en el orden de la
/// primera.
fn fusionar_valores_enum(actual: Vec<String>, nuevos: Vec<String>) -> Vec<String> {
    if actual.is_empty() { return nuevos; }
    actual.into_iter().filter(|v| nuevos.contains(v)).collect()
}

/// enum('a','b') de MySQL/MariaDB (information_schema.column_type).
/// Vacío si el tipo no es un enum.
fn valores_enum_mysql(column_type: &str) -> Vec<String> {
    let chars: Vec<char> = column_type.chars().collect();
    let i = saltar_espacios(&chars, 0);
    if !palabra_en(&chars, i, "enum") { return Vec::new(); }
    let mut j = saltar_espacios(&chars, i + 4);
    if chars.get(j) != Some(&'(') { return Vec::new(); }
    j += 1;
    let mut valores = Vec::new();
    loop {
        j = saltar_espacios(&chars, j);
        let Some((valor, siguiente)) = leer_literal(&chars, j, true)
            else { return Vec::new() };
        valores.push(valor);
        j = saltar_espacios(&chars, siguiente);
        match chars.get(j) {
            Some(',') => { j += 1; }
            Some(')') => return valores,
            _ => return Vec::new(),
        }
    }
}

/// Fin (exclusivo) del paréntesis que abre en `i`, respetando
/// literales e identificadores citados. None si no cierra.
fn fin_parentesis(chars: &[char], i: usize) -> Option<usize> {
    let mut profundidad = 0usize;
    let mut j = i;
    while j < chars.len() {
        match chars[j] {
            '\'' => { j = leer_literal(chars, j, false)?.1; }
            '"' | '`' | '[' => { j = leer_identificador(chars, j)?.1; }
            '(' => { profundidad += 1; j += 1; }
            ')' => {
                profundidad -= 1;
                j += 1;
                if profundidad == 0 { return Some(j); }
            }
            _ => { j += 1; }
        }
    }
    None
}

/// CHECK(col IN (...)) de un CREATE TABLE de SQLite: mapa nombre de
/// columna en minúsculas -> valores permitidos. Admite el CHECK en
/// la columna o a nivel de tabla y formas como
/// CHECK(col IN (...) OR col IS NULL). Un NOT IN no es un enum.
fn valores_enum_check_sqlite(sql: &str)
    -> std::collections::HashMap<String, Vec<String>>
{
    let chars: Vec<char> = sql.chars().collect();
    let mut mapa: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\'' {
            // No buscar CHECK dentro de un literal.
            match leer_literal(&chars, i, false) {
                Some((_, siguiente)) => { i = siguiente; continue; }
                None => break,
            }
        }
        if !palabra_en(&chars, i, "check") { i += 1; continue; }
        let apertura = saltar_espacios(&chars, i + 5);
        if chars.get(apertura) != Some(&'(') { i += 5; continue; }
        let Some(fin) = fin_parentesis(&chars, apertura) else { break };
        // Dentro del CHECK: patrones identificador IN (lista),
        // saltando los literales para no casar texto entre comillas.
        let mut j = apertura + 1;
        while j + 1 < fin {
            if chars[j] == '\'' {
                match leer_literal(&chars, j, false) {
                    Some((_, siguiente)) => { j = siguiente; continue; }
                    None => break,
                }
            }
            let Some((columna, tras_nombre)) = leer_identificador(&chars, j)
                else { j += 1; continue };
            let tras_espacios = saltar_espacios(&chars, tras_nombre);
            if palabra_en(&chars, tras_espacios, "in") {
                if let Some((valores, siguiente)) =
                    lista_tras_in(&chars, tras_espacios + 2) {
                    // col NOT IN (...) llega aquí como columna «not»:
                    // no es un enum.
                    if !columna.eq_ignore_ascii_case("not") {
                        let clave = columna.to_lowercase();
                        let actual = mapa.remove(&clave).unwrap_or_default();
                        mapa.insert(clave,
                                    fusionar_valores_enum(actual, valores));
                    }
                    j = siguiente;
                    continue;
                }
            }
            j = tras_nombre.max(j + 1);
        }
        i = fin;
    }
    mapa
}

/// Valores de un CHECK de SQL Server para su columna (la columna ya
/// la da sys.check_constraints.parent_column_id): [col] IN ('a','b')
/// o la cadena de igualdades [col]='a' OR [col]='b' que genera el
/// diseñador. Vacío si la definición no encaja.
fn valores_enum_check_sqlserver(definicion: &str, columna: &str) -> Vec<String> {
    let chars: Vec<char> = definicion.chars().collect();
    let mut igualdades: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\'' {
            match leer_literal(&chars, i, false) {
                Some((_, siguiente)) => { i = siguiente; continue; }
                None => break,
            }
        }
        let Some((nombre, tras_nombre)) = leer_identificador(&chars, i)
            else { i += 1; continue };
        if !nombre.eq_ignore_ascii_case(columna) {
            i = tras_nombre.max(i + 1);
            continue;
        }
        let j = saltar_espacios(&chars, tras_nombre);
        if palabra_en(&chars, j, "in") {
            if let Some((valores, _)) = lista_tras_in(&chars, j + 2) {
                return valores;
            }
        }
        if chars.get(j) == Some(&'=') {
            let mut k = saltar_espacios(&chars, j + 1);
            if matches!(chars.get(k), Some('N') | Some('n'))
                && chars.get(k + 1) == Some(&'\'') {
                k += 1;
            }
            if let Some((valor, siguiente)) = leer_literal(&chars, k, false) {
                if !igualdades.contains(&valor) {
                    igualdades.push(valor);
                }
                i = siguiente;
                continue;
            }
        }
        i = tras_nombre.max(i + 1);
    }
    igualdades
}

// ---------- Valores de filtro/clave/cambios como parámetros ----------

/// Valor ya convertido según la columna, listo para enlazar como
/// parámetro en cualquier motor. Nulo no se enlaza: es IS NULL en el
/// WHERE y NULL en el SET.
#[derive(Clone, Debug)]
enum ValorParam {
    Nulo,
    Bool(bool),
    Entero(i64),
    EnteroSinSigno(u64),
    Real(f64),
    Texto(String),
    Bytes(Vec<u8>),
}

fn es_columna_bool(tipo: &str, columna: &ColumnaBd) -> bool {
    match tipo {
        "postgresql" => columna.tipo_base == "boolean",
        // MySQL no tiene booleanos: BOOLEAN es tinyint(1) y bit(1)
        // también se usa como tal (igual que al leer filas).
        "mysql" => columna.tipo.starts_with("tinyint(1)")
            || columna.tipo == "bit(1)",
        "sqlserver" => columna.tipo_base == "bit",
        _ => columna.tipo_base.contains("bool"),
    }
}

fn es_columna_blob(tipo: &str, columna: &ColumnaBd) -> bool {
    match tipo {
        "postgresql" => columna.tipo_base == "bytea",
        "mysql" => matches!(columna.tipo_base.as_str(),
            "tinyblob" | "blob" | "mediumblob" | "longblob"
            | "binary" | "varbinary"),
        "sqlserver" => matches!(columna.tipo_base.as_str(),
            "binary" | "varbinary" | "image"),
        _ => columna.tipo_base.contains("blob"),
    }
}

fn es_columna_json(tipo: &str, columna: &ColumnaBd) -> bool {
    match tipo {
        "postgresql" => matches!(columna.tipo_base.as_str(), "json" | "jsonb"),
        "mysql" => columna.tipo_base == "json",
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum CategoriaNumerica { Entera, Decimal, Real }

/// Categoría numérica de la columna; None si no es numérica (o es
/// SQLite, donde la afinidad de la columna convierte el valor tal
/// cual llega en JSON).
fn categoria_numerica(tipo: &str, columna: &ColumnaBd)
    -> Option<CategoriaNumerica>
{
    use CategoriaNumerica::*;
    let base = columna.tipo_base.as_str();
    match tipo {
        "postgresql" => match base {
            "smallint" | "integer" | "bigint" => Some(Entera),
            // numeric/money/oid viajan como texto y se castean en el
            // SQL ($1::text::numeric): sin perder precisión por un float.
            "numeric" | "money" | "oid" => Some(Decimal),
            "real" | "double precision" => Some(Real),
            _ => None,
        },
        "mysql" => match base {
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint"
            | "year" | "bit" => Some(Entera),
            "decimal" | "numeric" => Some(Decimal),
            "float" | "double" | "real" => Some(Real),
            _ => None,
        },
        "sqlserver" => match base {
            "tinyint" | "smallint" | "int" | "bigint" => Some(Entera),
            // Como texto: SQL Server convierte nvarchar a
            // decimal/money al comparar y al asignar.
            "decimal" | "numeric" | "money" | "smallmoney" => Some(Decimal),
            "float" | "real" => Some(Real),
            _ => None,
        },
        _ => None,
    }
}

/// ¿Texto decimal válido (signo, dígitos, parte decimal y exponente
/// opcionales)? Sin aceptar inf/NaN, que parse::<f64> sí aceptaría.
fn es_decimal_valido(texto: &str) -> bool {
    let mut digitos = 0;
    let mut punto = false;
    let mut exponente = false;
    for (i, c) in texto.chars().enumerate() {
        match c {
            '0'..='9' => digitos += 1,
            '+' | '-' if i == 0 || matches!(texto.chars().nth(i - 1),
                                            Some('e') | Some('E')) => {}
            '.' if !punto && !exponente => punto = true,
            'e' | 'E' if !exponente && digitos > 0 => exponente = true,
            _ => return false,
        }
    }
    // Debe acabar en dígito: «1e» o «1e+» no son números.
    digitos > 0 && texto.chars().last().is_some_and(|c| c.is_ascii_digit())
}

/// «0x…» hexadecimal (el formato en que se devuelven los blobs) a
/// bytes. None si no tiene esa forma.
fn decodificar_hex_0x(texto: &str) -> Option<Vec<u8>> {
    let hex = texto.strip_prefix("0x").or_else(|| texto.strip_prefix("0X"))?;
    if hex.len() % 2 != 0 { return None; }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let mut chars = hex.chars();
    while let (Some(a), Some(b)) = (chars.next(), chars.next()) {
        bytes.push(u8::from_str_radix(&format!("{a}{b}"), 16).ok()?);
    }
    Some(bytes)
}

fn entero_desde_numero(tipo: &str, columna: &ColumnaBd, numero: &serde_json::Number)
    -> Result<ValorParam, String>
{
    if let Some(v) = numero.as_i64() {
        return Ok(ValorParam::Entero(v));
    }
    if let Some(v) = numero.as_u64() {
        // Solo MySQL/MariaDB tiene enteros sin signo de 64 bits.
        return if tipo == "mysql" {
            Ok(ValorParam::EnteroSinSigno(v))
        } else {
            Err(format!("el valor para «{}» supera el rango de la columna",
                        columna.nombre))
        };
    }
    match numero.as_f64() {
        Some(v) if v.fract() == 0.0 && v >= i64::MIN as f64
            && v <= i64::MAX as f64 => Ok(ValorParam::Entero(v as i64)),
        _ => Err(format!("el valor para «{}» debe ser un número entero",
                         columna.nombre)),
    }
}

/// Convierte un valor JSON al tipo de la columna. Con
/// `validar_enum`, un valor para una columna enum conocida debe ser
/// una de sus etiquetas (filtro y cambios; en la clave no se valida,
/// para poder identificar filas con valores fuera del CHECK).
fn convertir_valor(tipo: &str, columna: &ColumnaBd, valor: &Value,
                   validar_enum: bool) -> Result<ValorParam, String>
{
    if valor.is_null() {
        return Ok(ValorParam::Nulo);
    }
    if validar_enum && !columna.valores_enum.is_empty() {
        return match valor.as_str() {
            Some(s) if columna.valores_enum.iter().any(|v| v == s) => {
                Ok(ValorParam::Texto(s.to_string()))
            }
            _ => Err(format!(
                "el valor para «{}» debe ser uno de: {}",
                columna.nombre, columna.valores_enum.join(", "))),
        };
    }
    if es_columna_bool(tipo, columna) {
        return match valor {
            Value::Bool(b) => Ok(ValorParam::Bool(*b)),
            Value::Number(n) if n.as_i64() == Some(0) => Ok(ValorParam::Bool(false)),
            Value::Number(n) if n.as_i64() == Some(1) => Ok(ValorParam::Bool(true)),
            Value::String(s) => match s.trim().to_lowercase().as_str() {
                "true" | "t" | "yes" | "on" | "1" => Ok(ValorParam::Bool(true)),
                "false" | "f" | "no" | "off" | "0" => Ok(ValorParam::Bool(false)),
                _ => Err(format!("el valor para «{}» debe ser booleano",
                                 columna.nombre)),
            },
            _ => Err(format!("el valor para «{}» debe ser booleano",
                             columna.nombre)),
        };
    }
    if es_columna_blob(tipo, columna) {
        return match valor.as_str() {
            Some(s) => match decodificar_hex_0x(s) {
                Some(bytes) => Ok(ValorParam::Bytes(bytes)),
                // En PostgreSQL el texto se castea a bytea (formato
                // \x… o escape); en el resto son los bytes del texto.
                None if tipo == "postgresql" => {
                    Ok(ValorParam::Texto(s.to_string()))
                }
                None => Ok(ValorParam::Bytes(s.as_bytes().to_vec())),
            },
            None => Err(format!("el valor para «{}» debe ser texto \
                                 hexadecimal 0x…", columna.nombre)),
        };
    }
    if es_columna_json(tipo, columna)
        && matches!(valor, Value::Object(_) | Value::Array(_)) {
        return Ok(ValorParam::Texto(valor.to_string()));
    }
    if let Some(categoria) = categoria_numerica(tipo, columna) {
        return match (categoria, valor) {
            (CategoriaNumerica::Entera, Value::Number(n)) => {
                entero_desde_numero(tipo, columna, n)
            }
            (CategoriaNumerica::Entera, Value::String(s)) => {
                let s = s.trim();
                if let Ok(v) = s.parse::<i64>() {
                    Ok(ValorParam::Entero(v))
                } else if tipo == "mysql" {
                    s.parse::<u64>().map(ValorParam::EnteroSinSigno)
                        .map_err(|_| format!(
                            "el valor para «{}» debe ser un número entero",
                            columna.nombre))
                } else {
                    Err(format!("el valor para «{}» debe ser un número entero",
                                columna.nombre))
                }
            }
            (CategoriaNumerica::Decimal, Value::Number(n)) => {
                Ok(ValorParam::Texto(n.to_string()))
            }
            (CategoriaNumerica::Decimal, Value::String(s)) => {
                let s = s.trim();
                if es_decimal_valido(s) {
                    Ok(ValorParam::Texto(s.to_string()))
                } else {
                    Err(format!("el valor para «{}» debe ser un número",
                                columna.nombre))
                }
            }
            (CategoriaNumerica::Real, Value::Number(n)) => {
                Ok(ValorParam::Real(n.as_f64().unwrap_or(0.0)))
            }
            (CategoriaNumerica::Real, Value::String(s)) => {
                s.trim().parse::<f64>().map(ValorParam::Real)
                    .map_err(|_| format!("el valor para «{}» debe ser un número",
                                         columna.nombre))
            }
            _ => Err(format!("el valor para «{}» debe ser un número",
                             columna.nombre)),
        };
    }
    // Texto y resto de tipos (fechas, uuid, enum sin validar…): el
    // motor convierte el texto según la columna; un número o un
    // booleano JSON se escriben tal cual.
    match valor {
        Value::String(s) => Ok(ValorParam::Texto(s.clone())),
        Value::Number(n) => Ok(ValorParam::Texto(n.to_string())),
        Value::Bool(b) => Ok(ValorParam::Texto(b.to_string())),
        _ => Err(format!("valor no válido para la columna «{}»",
                         columna.nombre)),
    }
}

/// Marcador de parámetro según el dialecto (índice desde 1).
fn marcador(tipo: &str, indice: usize) -> String {
    match tipo {
        "postgresql" => format!("${indice}"),
        "sqlserver" => format!("@P{indice}"),
        _ => "?".to_string(),
    }
}

/// ¿En PostgreSQL un parámetro de texto encaja tal cual con la
/// columna, sin castear? (citext es USER-DEFINED pero textual.)
fn es_texto_postgresql(columna: &ColumnaBd) -> bool {
    matches!(columna.tipo_base.as_str(),
             "text" | "character varying" | "character" | "name")
        || columna.tipo_cast.contains("citext")
}

/// Condición «columna = parámetro» (o IS NULL) para el WHERE. En
/// PostgreSQL el texto se castea al tipo de la columna pasando por
/// text ($1::text::uuid, $1::text::numeric…): con un solo cast el
/// servidor infiere el parámetro como el tipo destino y el driver
/// no sabe serializar texto contra uuid/numeric/fechas/json…
/// («error serializing parameter»). Salvo en tipos definidos por el
/// usuario (enums), donde se compara como texto para que una clave
/// con un valor fuera del enum no falle al castear.
fn condicion_igualdad(tipo: &str, columna: &ColumnaBd, valor: &ValorParam,
                      indice: usize) -> String {
    let q = citar_identificador(tipo, &columna.nombre);
    match valor {
        ValorParam::Nulo => format!("{q} IS NULL"),
        ValorParam::Texto(_) if tipo == "postgresql"
            && !es_texto_postgresql(columna) => {
            if columna.tipo_base == "user-defined" {
                format!("{q}::text = ${indice}")
            } else {
                format!("{q} = ${indice}::text::{}", columna.tipo_cast)
            }
        }
        _ => format!("{q} = {}", marcador(tipo, indice)),
    }
}

/// Asignación «columna = parámetro» (o NULL) para el SET. En
/// PostgreSQL el texto se castea también a los tipos definidos por
/// el usuario (el enum de destino), porque ahí sí hay que escribir
/// un valor de ese tipo; siempre pasando por text, como en
/// condicion_igualdad.
fn asignacion(tipo: &str, columna: &ColumnaBd, valor: &ValorParam,
              indice: usize) -> String {
    let q = citar_identificador(tipo, &columna.nombre);
    match valor {
        ValorParam::Nulo => format!("{q} = NULL"),
        ValorParam::Texto(_) if tipo == "postgresql"
            && !es_texto_postgresql(columna) => {
            format!("{q} = ${indice}::text::{}", columna.tipo_cast)
        }
        _ => format!("{q} = {}", marcador(tipo, indice)),
    }
}

fn buscar_columna<'a>(columnas: &'a [ColumnaBd], nombre: &str, papel: &str)
    -> Result<&'a ColumnaBd, String>
{
    columnas.iter().find(|c| c.nombre == nombre)
        .ok_or_else(|| format!("la columna {papel} «{nombre}» no existe en la tabla"))
}

/// WHERE del filtro de consultar_tabla_bd ("" si no hay filtro) y
/// sus parámetros en orden de marcador.
fn preparar_filtro(tipo: &str, columnas: &[ColumnaBd], consulta: &ConsultaTabla)
    -> Result<(String, Vec<(ColumnaBd, ValorParam)>), String>
{
    let Some((nombre, valor)) = &consulta.filtro else {
        return Ok((String::new(), Vec::new()));
    };
    let columna = buscar_columna(columnas, nombre, "de filtro")?;
    let convertido = convertir_valor(tipo, columna, valor, true)?;
    let sql = format!(" WHERE {}",
                      condicion_igualdad(tipo, columna, &convertido, 1));
    let parametros = if matches!(convertido, ValorParam::Nulo) {
        Vec::new()
    } else {
        vec![(columna.clone(), convertido)]
    };
    Ok((sql, parametros))
}

/// UPDATE de actualizar_fila_bd y sus parámetros en orden de
/// marcador (primero los del SET, luego los del WHERE). Exige tabla
/// (no vista), columnas reales, cambios no generados y, si hay clave
/// primaria, que la clave la incluya entera.
fn preparar_actualizacion(tipo: &str, tabla: &TablaBd,
                          columnas: &[ColumnaBd],
                          actualizacion: &ActualizacionFila)
    -> Result<(String, Vec<(ColumnaBd, ValorParam)>), String>
{
    if tabla.tipo == "vista" {
        return Err(format!(
            "«{}» es una vista; actualizar_fila_bd solo actualiza tablas",
            tabla.nombre));
    }
    let primarias: Vec<&str> = columnas.iter()
        .filter(|c| c.clave_primaria)
        .map(|c| c.nombre.as_str()).collect();
    let faltan: Vec<&str> = primarias.iter()
        .filter(|pk| !actualizacion.clave.iter().any(|(n, _)| n == *pk))
        .copied().collect();
    if !faltan.is_empty() {
        return Err(format!(
            "la clave debe incluir la clave primaria completa de «{}»; \
             faltan: {}", tabla.nombre, faltan.join(", ")));
    }
    let mut parametros: Vec<(ColumnaBd, ValorParam)> = Vec::new();
    let mut indice = 0usize;
    let mut siguiente_indice = |valor: &ValorParam| {
        if matches!(valor, ValorParam::Nulo) {
            0 // sin marcador: NULL / IS NULL
        } else {
            indice += 1;
            indice
        }
    };
    let mut asignaciones = Vec::with_capacity(actualizacion.cambios.len());
    for (nombre, valor) in &actualizacion.cambios {
        let columna = buscar_columna(columnas, nombre, "de cambios")?;
        if columna.generada {
            return Err(format!(
                "la columna «{nombre}» es generada y no se puede actualizar"));
        }
        let convertido = convertir_valor(tipo, columna, valor, true)?;
        asignaciones.push(asignacion(
            tipo, columna, &convertido, siguiente_indice(&convertido)));
        if !matches!(convertido, ValorParam::Nulo) {
            parametros.push((columna.clone(), convertido));
        }
    }
    let mut condiciones = Vec::with_capacity(actualizacion.clave.len());
    for (nombre, valor) in &actualizacion.clave {
        let columna = buscar_columna(columnas, nombre, "de clave")?;
        let convertido = convertir_valor(tipo, columna, valor, false)?;
        condiciones.push(condicion_igualdad(
            tipo, columna, &convertido, siguiente_indice(&convertido)));
        if !matches!(convertido, ValorParam::Nulo) {
            parametros.push((columna.clone(), convertido));
        }
    }
    let sql = format!("UPDATE {} SET {} WHERE {}",
                      nombre_cualificado(tipo, tabla),
                      asignaciones.join(", "),
                      condiciones.join(" AND "));
    Ok((sql, parametros))
}

/// Parámetro enlazado de MySQL/MariaDB.
fn parametro_mysql(valor: &ValorParam) -> mysql::Value {
    match valor {
        ValorParam::Nulo => mysql::Value::NULL,
        ValorParam::Bool(b) => mysql::Value::Int(if *b { 1 } else { 0 }),
        ValorParam::Entero(v) => mysql::Value::Int(*v),
        ValorParam::EnteroSinSigno(v) => mysql::Value::UInt(*v),
        ValorParam::Real(v) => mysql::Value::Double(*v),
        ValorParam::Texto(s) => mysql::Value::Bytes(s.as_bytes().to_vec()),
        ValorParam::Bytes(b) => mysql::Value::Bytes(b.clone()),
    }
}

/// Parámetro enlazado de SQLite.
fn parametro_sqlite(valor: &ValorParam) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match valor {
        ValorParam::Nulo => V::Null,
        ValorParam::Bool(b) => V::Integer(if *b { 1 } else { 0 }),
        ValorParam::Entero(v) => V::Integer(*v),
        // convertir_valor no produce sin signo fuera de MySQL.
        ValorParam::EnteroSinSigno(v) => V::Integer(*v as i64),
        ValorParam::Real(v) => V::Real(*v),
        ValorParam::Texto(s) => V::Text(s.clone()),
        ValorParam::Bytes(b) => V::Blob(b.clone()),
    }
}

/// Parámetro enlazado de SQL Server (nvarchar para el texto: SQL
/// Server lo convierte al tipo de la columna al comparar/asignar).
struct ParametroSqlServer(ValorParam);

impl tiberius::ToSql for ParametroSqlServer {
    fn to_sql(&self) -> tiberius::ColumnData<'_> {
        match &self.0 {
            ValorParam::Nulo => tiberius::ColumnData::String(None),
            ValorParam::Bool(b) => b.to_sql(),
            ValorParam::Entero(v) => v.to_sql(),
            ValorParam::EnteroSinSigno(v) => {
                tiberius::ColumnData::I64(Some(*v as i64))
            }
            ValorParam::Real(v) => v.to_sql(),
            ValorParam::Texto(s) => s.to_sql(),
            ValorParam::Bytes(b) => b.to_sql(),
        }
    }
}

/// Parámetro enlazado de PostgreSQL. El tipo Rust debe coincidir con
/// el que infiere el servidor (smallint->i16, integer->i32…):
/// convertir_valor + el marcador con cast garantizan la pareja, y
/// `accepts` admite la unión de tipos que puede llevar.
#[derive(Debug)]
enum ParametroPostgresql {
    Bool(bool),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Texto(String),
    Bytes(Vec<u8>),
}

fn parametro_postgresql(columna: &ColumnaBd, valor: &ValorParam)
    -> Result<ParametroPostgresql, String>
{
    let rango = || format!("el valor para «{}» supera el rango de la columna",
                           columna.nombre);
    Ok(match valor {
        ValorParam::Bool(b) => ParametroPostgresql::Bool(*b),
        ValorParam::Entero(v) => match columna.tipo_base.as_str() {
            "smallint" => ParametroPostgresql::I16(
                i16::try_from(*v).map_err(|_| rango())?),
            "integer" => ParametroPostgresql::I32(
                i32::try_from(*v).map_err(|_| rango())?),
            _ => ParametroPostgresql::I64(*v),
        },
        ValorParam::EnteroSinSigno(_) => return Err(rango()),
        ValorParam::Real(v) => {
            if columna.tipo_base == "real" {
                ParametroPostgresql::F32(*v as f32)
            } else {
                ParametroPostgresql::F64(*v)
            }
        }
        ValorParam::Texto(s) => ParametroPostgresql::Texto(s.clone()),
        ValorParam::Bytes(b) => ParametroPostgresql::Bytes(b.clone()),
        ValorParam::Nulo => return Err(
            "error interno: un nulo no se enlaza como parámetro".into()),
    })
}

fn parametros_postgresql(parametros: &[(ColumnaBd, ValorParam)])
    -> Result<Vec<ParametroPostgresql>, String>
{
    parametros.iter()
        .map(|(columna, valor)| parametro_postgresql(columna, valor))
        .collect()
}

fn referencias_postgresql(parametros: &[ParametroPostgresql])
    -> Vec<&(dyn postgres::types::ToSql + Sync)>
{
    parametros.iter()
        .map(|p| p as &(dyn postgres::types::ToSql + Sync))
        .collect()
}

impl postgres::types::ToSql for ParametroPostgresql {
    fn to_sql(&self, ty: &postgres::types::Type, out: &mut bytes::BytesMut)
        -> Result<postgres::types::IsNull,
                  Box<dyn std::error::Error + Sync + Send>>
    {
        match self {
            ParametroPostgresql::Bool(v) => v.to_sql(ty, out),
            ParametroPostgresql::I16(v) => v.to_sql(ty, out),
            ParametroPostgresql::I32(v) => v.to_sql(ty, out),
            ParametroPostgresql::I64(v) => v.to_sql(ty, out),
            ParametroPostgresql::F32(v) => v.to_sql(ty, out),
            ParametroPostgresql::F64(v) => v.to_sql(ty, out),
            ParametroPostgresql::Texto(v) => v.to_sql(ty, out),
            ParametroPostgresql::Bytes(v) => v.to_sql(ty, out),
        }
    }

    fn accepts(ty: &postgres::types::Type) -> bool {
        use postgres::types::Type;
        matches!(*ty, Type::BOOL | Type::INT2 | Type::INT4 | Type::INT8
                 | Type::FLOAT4 | Type::FLOAT8 | Type::BYTEA | Type::TEXT
                 | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN)
            || ty.name() == "citext"
    }

    postgres::types::to_sql_checked!();
}

/// Expresión SELECT de una columna, normalizada para que el valor
/// llegue en un tipo conocido: enteros, reales y booleanos como
/// tales; decimales, fechas y demás como texto sin perder precisión;
/// blobs recortados a 65 bytes en el servidor (64 para mostrar y 1
/// para saber que hay más) donde el motor lo permite.
fn expresion_columna(tipo: &str, columna: &ColumnaBd) -> String {
    let q = citar_identificador(tipo, &columna.nombre);
    let base = columna.tipo_base.as_str();
    match tipo {
        "postgresql" => match base {
            "boolean" => format!("{q}::boolean"),
            "smallint" | "integer" | "bigint" => format!("{q}::bigint"),
            "real" | "double precision" => format!("{q}::double precision"),
            "bytea" => format!("substring({q} from 1 for 65)::bytea"),
            _ => format!("{q}::text"),
        },
        "mysql" => match base {
            "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary"
            | "varbinary" | "geometry" | "point" | "linestring" | "polygon"
            | "multipoint" | "multilinestring" | "multipolygon"
            | "geometrycollection" => format!("SUBSTRING({q}, 1, 65)"),
            _ => q,
        },
        "sqlserver" => match base {
            "tinyint" | "smallint" | "int" | "bigint" => format!("CAST({q} AS BIGINT)"),
            "bit" => format!("CAST({q} AS BIT)"),
            "float" | "real" => format!("CAST({q} AS FLOAT)"),
            "decimal" | "numeric" | "money" | "smallmoney" =>
                format!("CAST({q} AS VARCHAR(50))"),
            "date" => format!("CONVERT(VARCHAR(10), {q}, 23)"),
            "time" => format!("CAST({q} AS VARCHAR(30))"),
            "datetime" | "smalldatetime" | "datetime2" =>
                format!("CONVERT(VARCHAR(30), {q}, 121)"),
            "datetimeoffset" => format!("CONVERT(VARCHAR(40), {q}, 121)"),
            "uniqueidentifier" => format!("CAST({q} AS VARCHAR(36))"),
            "binary" | "varbinary" | "image" =>
                format!("CAST(SUBSTRING({q}, 1, 65) AS VARBINARY(65))"),
            "timestamp" | "rowversion" => format!("CAST({q} AS VARBINARY(8))"),
            "char" | "nchar" => format!("RTRIM(CAST({q} AS NVARCHAR(MAX)))"),
            "varchar" | "nvarchar" | "text" | "ntext" | "xml" =>
                format!("CAST({q} AS NVARCHAR(MAX))"),
            _ => format!("TRY_CAST({q} AS NVARCHAR(MAX))"),
        },
        _ => q,
    }
}

fn sql_total(tipo: &str, tabla: &TablaBd, filtro_sql: &str) -> String {
    let conteo = if tipo == "sqlserver" { "COUNT_BIG(*)" } else { "COUNT(*)" };
    format!("SELECT {conteo} FROM {}{filtro_sql}",
            nombre_cualificado(tipo, tabla))
}

fn sql_consulta(tipo: &str, tabla: &TablaBd, columnas: &[ColumnaBd],
                orden_explicito: &Option<String>, consulta: &ConsultaTabla,
                filtro_sql: &str) -> String {
    let expresiones: Vec<String> = columnas.iter()
        .map(|c| expresion_columna(tipo, c)).collect();
    let orden = clausula_orden(tipo, columnas, orden_explicito,
                               &consulta.orden_direccion);
    // Enteros validados (página acotada en pagina_desde_json).
    let desplazamiento = (consulta.pagina - 1) * POR_PAGINA;
    if tipo == "sqlserver" {
        // OFFSET/FETCH exige ORDER BY aunque sea vacío.
        let orden = if orden.is_empty() {
            " ORDER BY (SELECT NULL)".to_string()
        } else { orden };
        format!("SELECT {} FROM {}{filtro_sql}{orden} OFFSET {desplazamiento} ROWS \
                 FETCH NEXT {POR_PAGINA} ROWS ONLY",
                expresiones.join(", "), nombre_cualificado(tipo, tabla))
    } else {
        format!("SELECT {} FROM {}{filtro_sql}{orden} \
                 LIMIT {POR_PAGINA} OFFSET {desplazamiento}",
                expresiones.join(", "), nombre_cualificado(tipo, tabla))
    }
}

/// Blob como cadena hexadecimal truncada: «0x…» con los primeros
/// 64 bytes y marcador si hay más (con el total si se conoce).
fn blob_a_string(bytes: &[u8], total: Option<usize>) -> Value {
    let mostrar = bytes.len().min(64);
    let hex: String = bytes[..mostrar].iter().map(|b| format!("{b:02x}")).collect();
    let hay_mas = total.map(|t| t > 64).unwrap_or(bytes.len() > 64);
    if hay_mas {
        match total {
            Some(t) => json!(format!("0x{hex}… ({t} bytes)")),
            None => json!(format!("0x{hex}… (truncado)")),
        }
    } else {
        json!(format!("0x{hex}"))
    }
}

/// Real como número JSON; NaN e infinitos no existen en JSON y van
/// como cadena.
fn real_a_json(valor: f64) -> Value {
    match serde_json::Number::from_f64(valor) {
        Some(n) => Value::Number(n),
        None if valor.is_nan() => json!("NaN"),
        None if valor > 0.0 => json!("Infinity"),
        None => json!("-Infinity"),
    }
}

/// Columnas JSON: el valor ya parseado si es JSON válido; si no, el
/// texto tal cual.
fn json_o_texto(texto: String) -> Value {
    serde_json::from_str(&texto).unwrap_or_else(|_| json!(texto))
}

// ---------- PostgreSQL ----------

/// Tablas y vistas del catálogo. `limite` (solo esquema_bd) acota
/// las filas leídas; es una constante interna, nunca texto del task.
fn catalogo_tablas_postgresql(cliente: &mut postgres::Client, limite: Option<usize>)
    -> Result<Vec<TablaBd>, String>
{
    let limite_sql = limite.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let filas = cliente.query(
        &format!(
            "SELECT table_schema, table_name, table_type \
             FROM information_schema.tables \
             WHERE table_type IN ('BASE TABLE', 'VIEW') \
               AND table_schema NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY table_schema, table_name{limite_sql}"),
        &[],
    ).map_err(|e| error_postgres(&e))?;
    Ok(filas.iter().map(|f| TablaBd {
        esquema: f.get(0), nombre: f.get(1),
        tipo: tipo_tabla(&f.get::<_, String>(2)),
    }).collect())
}

/// Tipo para mostrar a partir de information_schema.columns
/// (compartido por consultar_tabla_bd y esquema_bd).
fn formato_tipo_postgresql(
    data_type: &str, udt_name: &str,
    longitud: Option<i32>, precision: Option<i32>, escala: Option<i32>,
) -> String {
    match data_type {
        "ARRAY" => {
            // udt_name es el tipo del elemento con «_» delante y en
            // su nombre interno (int4, varchar…): se traduce al
            // nombre que se muestra en el resto de columnas.
            let elemento = match udt_name.trim_start_matches('_') {
                "int2" => "smallint",
                "int4" => "integer",
                "int8" => "bigint",
                "float4" => "real",
                "float8" => "double precision",
                "bool" => "boolean",
                "varchar" => "character varying",
                "bpchar" => "character",
                "timestamptz" => "timestamp with time zone",
                "timestamp" => "timestamp without time zone",
                "timetz" => "time with time zone",
                "time" => "time without time zone",
                otro => otro,
            };
            format!("{elemento}[]")
        }
        "USER-DEFINED" => udt_name.to_string(),
        "character varying" | "character" | "bit" | "bit varying" => {
            match longitud {
                Some(n) => format!("{data_type}({n})"),
                None => data_type.to_string(),
            }
        }
        "numeric" => match precision {
            Some(p) => format!("numeric({p},{})", escala.unwrap_or(0)),
            None => data_type.to_string(),
        },
        _ => data_type.to_string(),
    }
}

/// Tipo SQL al que castear un parámetro de texto en PostgreSQL: el
/// tipo definido por el usuario cualificado con su esquema (enums),
/// el array tal cual se muestra, o el data_type sin longitud ni
/// precisión (numeric, timestamp with time zone…).
fn tipo_cast_postgresql(data_type: &str, udt_schema: &str, udt_name: &str,
                        tipo_mostrar: &str) -> String {
    match data_type {
        "USER-DEFINED" => format!("{}.{}",
            citar_identificador("postgresql", udt_schema),
            citar_identificador("postgresql", udt_name)),
        "ARRAY" => tipo_mostrar.to_string(),
        _ => data_type.to_string(),
    }
}

/// Etiquetas de los tipos enum de PostgreSQL, por (esquema, tipo) y
/// en su orden de declaración. Con `tabla`, solo los tipos que usa
/// esa tabla; sin ella, todos los de esquemas no del sistema (para
/// esquema_bd, con límite).
fn valores_enum_postgresql(cliente: &mut postgres::Client,
                           tabla: Option<&TablaBd>)
    -> Result<std::collections::HashMap<(String, String), Vec<String>>, String>
{
    let filas = match tabla {
        Some(tabla) => cliente.query(
            "SELECT n.nspname, t.typname, e.enumlabel \
             FROM pg_type t \
             JOIN pg_enum e ON e.enumtypid = t.oid \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE (n.nspname, t.typname) IN ( \
                 SELECT udt_schema, udt_name \
                 FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = $2 \
                   AND data_type = 'USER-DEFINED') \
             ORDER BY n.nspname, t.typname, e.enumsortorder",
            &[&tabla.esquema, &tabla.nombre],
        ),
        None => cliente.query(
            &format!(
                "SELECT n.nspname, t.typname, e.enumlabel \
                 FROM pg_type t \
                 JOIN pg_enum e ON e.enumtypid = t.oid \
                 JOIN pg_namespace n ON n.oid = t.typnamespace \
                 WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
                 ORDER BY n.nspname, t.typname, e.enumsortorder \
                 LIMIT {}", MAX_VALORES_ENUM + 1),
            &[],
        ),
    }.map_err(|e| error_postgres(&e))?;
    if tabla.is_none() {
        comprobar_limite(filas.len(), MAX_VALORES_ENUM, "valores enum")?;
    }
    let mut mapa: std::collections::HashMap<(String, String), Vec<String>> =
        std::collections::HashMap::new();
    for fila in &filas {
        mapa.entry((fila.get(0), fila.get(1)))
            .or_default()
            .push(fila.get(2));
    }
    Ok(mapa)
}

fn catalogo_columnas_postgresql(cliente: &mut postgres::Client, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    let filas = cliente.query(
        "SELECT c.column_name, c.data_type, c.udt_name, c.udt_schema, \
                c.character_maximum_length, c.numeric_precision, \
                c.numeric_scale, c.is_generated, \
                EXISTS (SELECT 1 \
                        FROM information_schema.table_constraints tc \
                        JOIN information_schema.key_column_usage kcu \
                          ON kcu.constraint_schema = tc.constraint_schema \
                         AND kcu.constraint_name = tc.constraint_name \
                         AND kcu.table_schema = tc.table_schema \
                         AND kcu.table_name = tc.table_name \
                        WHERE tc.constraint_type = 'PRIMARY KEY' \
                          AND tc.table_schema = c.table_schema \
                          AND tc.table_name = c.table_name \
                          AND kcu.column_name = c.column_name) \
         FROM information_schema.columns c \
         WHERE c.table_schema = $1 AND c.table_name = $2 \
         ORDER BY c.ordinal_position",
        &[&tabla.esquema, &tabla.nombre],
    ).map_err(|e| error_postgres(&e))?;
    let enums = valores_enum_postgresql(cliente, Some(tabla))?;
    Ok(filas.iter().map(|f| {
        let nombre: String = f.get(0);
        let data_type: String = f.get(1);
        let udt_name: String = f.get(2);
        let udt_schema: String = f.get(3);
        let tipo = formato_tipo_postgresql(
            &data_type, &udt_name, f.get(4), f.get(5), f.get(6));
        let mut columna = ColumnaBd::nueva(
            nombre, tipo.clone(), data_type.to_lowercase());
        columna.clave_primaria = f.get(8);
        columna.generada = f.get::<_, String>(7) == "ALWAYS";
        columna.tipo_cast = tipo_cast_postgresql(
            &data_type, &udt_schema, &udt_name, &tipo);
        if data_type == "USER-DEFINED" {
            columna.valores_enum = enums
                .get(&(udt_schema, udt_name)).cloned().unwrap_or_default();
        }
        columna
    }).collect())
}

fn valor_postgresql(fila: &postgres::Row, indice: usize, columna: &ColumnaBd) -> Value {
    // La expresión SELECT ya normalizó el tipo (ver expresion_columna).
    match columna.tipo_base.as_str() {
        "boolean" => match fila.get::<_, Option<bool>>(indice) {
            Some(v) => json!(v), None => Value::Null,
        },
        "smallint" | "integer" | "bigint" => match fila.get::<_, Option<i64>>(indice) {
            Some(v) => json!(v), None => Value::Null,
        },
        "real" | "double precision" => match fila.get::<_, Option<f64>>(indice) {
            Some(v) => real_a_json(v), None => Value::Null,
        },
        "bytea" => match fila.get::<_, Option<Vec<u8>>>(indice) {
            Some(v) => blob_a_string(&v, None), None => Value::Null,
        },
        "json" | "jsonb" => match fila.get::<_, Option<String>>(indice) {
            Some(v) => json_o_texto(v), None => Value::Null,
        },
        // numeric/money/fechas/uuid/enums/arrays… llegan como texto
        // del propio PostgreSQL, sin perder precisión.
        _ => match fila.get::<_, Option<String>>(indice) {
            Some(v) => json!(v), None => Value::Null,
        },
    }
}

fn listar_tablas_postgresql(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    let mut cliente = conectar_postgresql(c)?;
    catalogo_tablas_postgresql(&mut cliente, None)
}

fn consultar_postgresql(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    let mut cliente = conectar_postgresql(c)?;
    let tablas = catalogo_tablas_postgresql(&mut cliente, None)?;
    let tabla = resolver_tabla("postgresql", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_postgresql(&mut cliente, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let (filtro_sql, parametros) =
        preparar_filtro("postgresql", &columnas, consulta)?;
    let parametros = parametros_postgresql(&parametros)?;
    let referencias = referencias_postgresql(&parametros);
    let total: i64 = cliente.query_one(
        &sql_total("postgresql", &tabla, &filtro_sql), &referencias[..],
    ).map_err(|e| error_postgres(&e))?.get(0);
    let filas_sql = cliente.query(
        &sql_consulta("postgresql", &tabla, &columnas, &orden, consulta,
                      &filtro_sql),
        &referencias[..],
    ).map_err(|e| error_postgres(&e))?;
    let filas = filas_sql.iter().map(|fila| {
        columnas.iter().enumerate()
            .map(|(i, col)| valor_postgresql(fila, i, col)).collect()
    }).collect();
    Ok(ResultadoConsulta { columnas, filas, total: total.max(0) as u64 })
}

fn actualizar_postgresql(c: &ConexionBd, actualizacion: &ActualizacionFila)
    -> Result<u64, String>
{
    // Única conexión de escritura de PostgreSQL: solo este task.
    let mut cliente = conectar_postgresql_escritura(c)?;
    let tablas = catalogo_tablas_postgresql(&mut cliente, None)?;
    let tabla = resolver_tabla("postgresql", &tablas,
                               &actualizacion.esquema, &actualizacion.tabla)?;
    let columnas = catalogo_columnas_postgresql(&mut cliente, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let (sql, parametros) =
        preparar_actualizacion("postgresql", &tabla, &columnas, actualizacion)?;
    let parametros = parametros_postgresql(&parametros)?;
    let referencias = referencias_postgresql(&parametros);
    cliente.execute(&sql, &referencias[..])
        .map_err(|e| error_postgres(&e))
}

fn esquema_postgresql(c: &ConexionBd) -> Result<EsquemaBd, String> {
    let mut cliente = conectar_postgresql(c)?;
    let tablas = catalogo_tablas_postgresql(
        &mut cliente, Some(MAX_TABLAS_ESQUEMA + 1))?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas listadas, con nullable y
    // clave primaria del catálogo. Una fila más que el límite para
    // detectar el exceso sin truncar en silencio.
    let filas = cliente.query(
        &format!(
            "SELECT c.table_schema, c.table_name, c.column_name, c.data_type, \
                    c.udt_name, c.udt_schema, c.character_maximum_length, \
                    c.numeric_precision, c.numeric_scale, c.is_nullable, \
                    EXISTS (SELECT 1 \
                            FROM information_schema.table_constraints tc \
                            JOIN information_schema.key_column_usage kcu \
                              ON kcu.constraint_schema = tc.constraint_schema \
                             AND kcu.constraint_name = tc.constraint_name \
                             AND kcu.table_schema = tc.table_schema \
                             AND kcu.table_name = tc.table_name \
                            WHERE tc.constraint_type = 'PRIMARY KEY' \
                              AND tc.table_schema = c.table_schema \
                              AND tc.table_name = c.table_name \
                              AND kcu.column_name = c.column_name) \
             FROM information_schema.columns c \
             JOIN information_schema.tables t \
               ON t.table_schema = c.table_schema \
              AND t.table_name = c.table_name \
             WHERE t.table_type IN ('BASE TABLE', 'VIEW') \
               AND t.table_schema NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY c.table_schema, c.table_name, c.ordinal_position \
             LIMIT {}", MAX_COLUMNAS_ESQUEMA + 1),
        &[],
    ).map_err(|e| error_postgres(&e))?;
    comprobar_limite(filas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Etiquetas de los tipos enum reales (pg_enum), por
    // (esquema, tipo): una columna USER-DEFINED de un tipo que no
    // está en el mapa (dominio, compuesto…) no es enum.
    let enums = valores_enum_postgresql(&mut cliente, None)?;
    let columnas: Vec<(String, String, ColumnaEsquema)> = filas.iter().map(|f| {
        let data_type: String = f.get(3);
        let udt_name: String = f.get(4);
        let udt_schema: String = f.get(5);
        let valores_enum = if data_type == "USER-DEFINED" {
            enums.get(&(udt_schema, udt_name.clone()))
                .cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        (f.get(0), f.get(1), ColumnaEsquema {
            nombre: f.get(2),
            tipo: formato_tipo_postgresql(
                &data_type, &udt_name, f.get(6), f.get(7), f.get(8)),
            nullable: f.get::<_, String>(9) == "YES",
            clave_primaria: f.get(10),
            valores_enum,
        })
    }).collect();
    // Claves foráneas desde pg_catalog: conkey/confkey emparejan
    // cada columna de origen con la suya de destino también en las
    // compuestas (information_schema no da ese emparejamiento sin
    // rodeos). El origen se limita a las tablas listadas; el destino
    // puede estar en otro esquema.
    let filas = cliente.query(
        &format!(
            "SELECT con.conname, nso.nspname, ro.relname, ao.attname, \
                    nsd.nspname, rd.relname, ad.attname \
             FROM pg_constraint con \
             JOIN pg_class ro ON ro.oid = con.conrelid \
             JOIN pg_namespace nso ON nso.oid = ro.relnamespace \
             JOIN pg_class rd ON rd.oid = con.confrelid \
             JOIN pg_namespace nsd ON nsd.oid = rd.relnamespace \
             JOIN information_schema.tables t \
               ON t.table_schema = nso.nspname \
              AND t.table_name = ro.relname \
              AND t.table_type = 'BASE TABLE' \
             JOIN LATERAL unnest(con.conkey, con.confkey) \
                  WITH ORDINALITY AS k(num_o, num_d, ord) ON true \
             JOIN pg_attribute ao \
               ON ao.attrelid = ro.oid AND ao.attnum = k.num_o \
             JOIN pg_attribute ad \
               ON ad.attrelid = rd.oid AND ad.attnum = k.num_d \
             WHERE con.contype = 'f' \
               AND nso.nspname NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY nso.nspname, ro.relname, con.conname, k.ord \
             LIMIT {}", MAX_RELACIONES_ESQUEMA + 1),
        &[],
    ).map_err(|e| error_postgres(&e))?;
    let relaciones: Vec<RelacionBd> = filas.iter().map(|f| RelacionBd {
        nombre: Some(f.get(0)),
        esquema_origen: esquema_opcional(&f.get::<_, String>(1)),
        tabla_origen: f.get(2),
        columna_origen: f.get(3),
        esquema_destino: esquema_opcional(&f.get::<_, String>(4)),
        tabla_destino: f.get(5),
        columna_destino: f.get(6),
    }).collect();
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- MySQL / MariaDB ----------

fn exigir_base_datos_mysql(c: &ConexionBd) -> Result<(), String> {
    if c.base_datos.is_empty() {
        return Err("el recurso no tiene una base de datos seleccionada; \
                    vuelve a guardarlo eligiendo una".into());
    }
    Ok(())
}

fn catalogo_tablas_mysql(conn: &mut mysql::Conn, limite: Option<usize>)
    -> Result<Vec<TablaBd>, String>
{
    use mysql::prelude::Queryable;
    let limite_sql = limite.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let filas: Vec<(String, String, String)> = conn.query(format!(
        "SELECT table_schema, table_name, table_type \
         FROM information_schema.tables \
         WHERE table_schema = DATABASE() \
           AND table_type IN ('BASE TABLE', 'VIEW') \
         ORDER BY table_name{limite_sql}"),
    ).map_err(|e| format!("MySQL: {e}"))?;
    Ok(filas.into_iter().map(|(esquema, nombre, tipo)| TablaBd {
        nombre, esquema, tipo: tipo_tabla(&tipo),
    }).collect())
}

fn catalogo_columnas_mysql(conn: &mut mysql::Conn, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    use mysql::prelude::Queryable;
    let filas: Vec<(String, String, String, String, String)> = conn.exec(
        "SELECT column_name, column_type, data_type, column_key, extra \
         FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = ? \
         ORDER BY ordinal_position",
        (tabla.nombre.clone(),),
    ).map_err(|e| format!("MySQL: {e}"))?;
    Ok(filas.into_iter().map(|(nombre, tipo, data_type, column_key, extra)| {
        let mut columna = ColumnaBd::nueva(
            nombre, tipo.clone(), data_type.to_lowercase());
        columna.clave_primaria = column_key == "PRI";
        columna.generada = extra.to_uppercase().contains("GENERATED");
        if columna.tipo_base == "enum" {
            columna.valores_enum = valores_enum_mysql(&tipo);
        }
        columna
    }).collect())
}

fn fraccion_micros(micros: u32) -> String {
    if micros == 0 { return String::new(); }
    let texto = format!(".{micros:06}");
    texto.trim_end_matches('0').to_string()
}

fn valor_mysql(valor: mysql::Value, columna: &ColumnaBd) -> Value {
    use mysql::Value as V;
    match valor {
        V::NULL => Value::Null,
        // MySQL no tiene booleanos: BOOLEAN es tinyint(1). Una
        // columna así con 0/1 se devuelve como booleano.
        V::Int(v) if columna.tipo.starts_with("tinyint(1)") && (v == 0 || v == 1) => {
            json!(v == 1)
        }
        V::Int(v) => json!(v),
        V::UInt(v) => json!(v),
        V::Float(v) => real_a_json(v as f64),
        V::Double(v) => real_a_json(v),
        V::Date(anio, mes, dia, hora, minuto, segundo, micros) => {
            if columna.tipo_base == "date" {
                json!(format!("{anio:04}-{mes:02}-{dia:02}"))
            } else {
                json!(format!("{anio:04}-{mes:02}-{dia:02} \
                               {hora:02}:{minuto:02}:{segundo:02}{}",
                              fraccion_micros(micros)))
            }
        }
        V::Time(negativo, dias, hora, minuto, segundo, micros) => {
            let horas = dias * 24 + hora as u32;
            json!(format!("{}{horas:02}:{minuto:02}:{segundo:02}{}",
                          if negativo { "-" } else { "" },
                          fraccion_micros(micros)))
        }
        V::Bytes(bytes) => match columna.tipo_base.as_str() {
            // bit(1) también se usa como booleano en MySQL.
            "bit" if columna.tipo == "bit(1)" && bytes.len() == 1
                && bytes[0] <= 1 => json!(bytes[0] == 1),
            // Decimal llega como texto: se devuelve tal cual, sin
            // pasar por un float que perdería precisión.
            "json" => json_o_texto(String::from_utf8_lossy(&bytes).into_owned()),
            "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary"
            | "varbinary" | "bit" | "geometry" | "point" | "linestring"
            | "polygon" | "multipoint" | "multilinestring" | "multipolygon"
            | "geometrycollection" => blob_a_string(&bytes, None),
            // Defensa: si algún valor numérico llegara como texto
            // (protocolo texto), se parsea según el tipo declarado.
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" => {
                let texto = String::from_utf8_lossy(&bytes);
                if columna.tipo.starts_with("tinyint(1)")
                    && (texto == "0" || texto == "1") {
                    json!(texto == "1")
                } else if columna.tipo.contains("unsigned") {
                    texto.parse::<u64>().map(|v| json!(v))
                        .unwrap_or_else(|_| json!(texto.into_owned()))
                } else {
                    texto.parse::<i64>().map(|v| json!(v))
                        .unwrap_or_else(|_| json!(texto.into_owned()))
                }
            }
            "float" | "double" | "real" => {
                let texto = String::from_utf8_lossy(&bytes);
                texto.parse::<f64>().map(real_a_json)
                    .unwrap_or_else(|_| json!(texto.into_owned()))
            }
            _ => json!(String::from_utf8_lossy(&bytes).into_owned()),
        },
    }
}

fn listar_tablas_mysql(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    catalogo_tablas_mysql(&mut conn, None)
}

fn consultar_mysql(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    use mysql::prelude::Queryable;
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    let tablas = catalogo_tablas_mysql(&mut conn, None)?;
    let tabla = resolver_tabla("mysql", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_mysql(&mut conn, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let (filtro_sql, parametros) = preparar_filtro("mysql", &columnas, consulta)?;
    let parametros: Vec<mysql::Value> = parametros.iter()
        .map(|(_, valor)| parametro_mysql(valor)).collect();
    let total: Option<u64> = conn.exec_first(
        sql_total("mysql", &tabla, &filtro_sql), parametros.clone(),
    ).map_err(|e| format!("MySQL: {e}"))?;
    // exec (protocolo binario) y no query (protocolo texto): así los
    // enteros, reales y fechas llegan ya tipados y no como texto.
    let filas_sql: Vec<mysql::Row> = conn.exec(
        sql_consulta("mysql", &tabla, &columnas, &orden, consulta, &filtro_sql),
        parametros,
    ).map_err(|e| format!("MySQL: {e}"))?;
    let filas = filas_sql.into_iter().map(|fila| {
        fila.unwrap().into_iter().zip(columnas.iter())
            .map(|(valor, col)| valor_mysql(valor, col)).collect()
    }).collect();
    Ok(ResultadoConsulta { columnas, filas, total: total.unwrap_or(0) })
}

fn actualizar_mysql(c: &ConexionBd, actualizacion: &ActualizacionFila)
    -> Result<u64, String>
{
    use mysql::prelude::Queryable;
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    let tablas = catalogo_tablas_mysql(&mut conn, None)?;
    let tabla = resolver_tabla("mysql", &tablas,
                               &actualizacion.esquema, &actualizacion.tabla)?;
    let columnas = catalogo_columnas_mysql(&mut conn, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let (sql, parametros) =
        preparar_actualizacion("mysql", &tabla, &columnas, actualizacion)?;
    let parametros: Vec<mysql::Value> = parametros.iter()
        .map(|(_, valor)| parametro_mysql(valor)).collect();
    // Ojo: MySQL/MariaDB cuentan filas cambiadas, no encontradas
    // (escribir el mismo valor cuenta 0), al contrario que el resto.
    let _: Vec<mysql::Row> = conn.exec(sql, parametros)
        .map_err(|e| format!("MySQL: {e}"))?;
    Ok(conn.affected_rows())
}

fn esquema_mysql(c: &ConexionBd) -> Result<EsquemaBd, String> {
    use mysql::prelude::Queryable;
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    let tablas = catalogo_tablas_mysql(&mut conn, Some(MAX_TABLAS_ESQUEMA + 1))?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas de la base de datos:
    // column_type es el tipo completo (varchar(50), decimal(10,2)…),
    // is_nullable el nulo y column_key = 'PRI' la clave primaria.
    let filas: Vec<(String, String, String, String, String, String)> = conn.query(
        format!(
            "SELECT c.table_schema, c.table_name, c.column_name, \
                    c.column_type, c.is_nullable, c.column_key \
             FROM information_schema.columns c \
             JOIN information_schema.tables t \
               ON t.table_schema = c.table_schema \
              AND t.table_name = c.table_name \
             WHERE c.table_schema = DATABASE() \
               AND t.table_type IN ('BASE TABLE', 'VIEW') \
             ORDER BY c.table_name, c.ordinal_position \
             LIMIT {}", MAX_COLUMNAS_ESQUEMA + 1),
    ).map_err(|e| format!("MySQL: {e}"))?;
    let columnas: Vec<(String, String, ColumnaEsquema)> = filas.into_iter()
        .map(|(esquema, tabla, nombre, tipo, is_nullable, column_key)| {
            // column_type de un enum es enum('a','b',…): de ahí
            // salen los valores; en el resto de tipos, vacío.
            let valores_enum = valores_enum_mysql(&tipo);
            (esquema, tabla, ColumnaEsquema {
                nombre, tipo,
                nullable: is_nullable == "YES",
                clave_primaria: column_key == "PRI",
                valores_enum,
            })
        }).collect();
    comprobar_limite(columnas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Claves foráneas: key_column_usage da una fila por par de
    // columnas (también en las compuestas, ordenadas por
    // ordinal_position) y el destino puede estar en otra base de
    // datos (referenced_table_schema).
    let filas: Vec<(String, String, String, String, String, String, String)> =
        conn.query(format!(
            "SELECT constraint_name, table_schema, table_name, column_name, \
                    referenced_table_schema, referenced_table_name, \
                    referenced_column_name \
             FROM information_schema.key_column_usage \
             WHERE table_schema = DATABASE() \
               AND referenced_table_name IS NOT NULL \
               AND referenced_column_name IS NOT NULL \
             ORDER BY table_name, constraint_name, ordinal_position \
             LIMIT {}", MAX_RELACIONES_ESQUEMA + 1),
        ).map_err(|e| format!("MySQL: {e}"))?;
    let relaciones: Vec<RelacionBd> = filas.into_iter().map(
        |(nombre, esquema_o, tabla_o, columna_o, esquema_d, tabla_d, columna_d)| {
            RelacionBd {
                nombre: Some(nombre),
                esquema_origen: esquema_opcional(&esquema_o),
                tabla_origen: tabla_o,
                columna_origen: columna_o,
                esquema_destino: esquema_opcional(&esquema_d),
                tabla_destino: tabla_d,
                columna_destino: columna_d,
            }
        }).collect();
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- SQL Server ----------

async fn catalogo_tablas_sqlserver(
    cliente: &mut ClienteSqlServer, limite: Option<usize>,
) -> Result<Vec<TablaBd>, String>
{
    let limite_sql = limite.map(|n| format!("TOP ({n}) ")).unwrap_or_default();
    let filas = consultar_sqlserver(cliente,
        &format!(
            "SELECT {limite_sql}s.name, o.name, o.type FROM sys.objects o \
             JOIN sys.schemas s ON s.schema_id = o.schema_id \
             WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
             ORDER BY s.name, o.name"),
        &[],
    ).await?;
    Ok(filas.iter().filter_map(|f| {
        Some(TablaBd {
            esquema: f.get::<&str, _>(0)?.to_string(),
            nombre: f.get::<&str, _>(1)?.to_string(),
            tipo: tipo_tabla(f.get::<&str, _>(2)?),
        })
    }).collect())
}

/// Tipo para mostrar en SQL Server (compartido por
/// consultar_tabla_bd y esquema_bd): el alias declarado si lo hay;
/// si no, el tipo del sistema con su longitud/precisión.
fn formato_tipo_sqlserver(
    tipo_declarado: &str, tipo_sistema: &str,
    max_length: i16, precision: u8, escala: u8,
) -> String {
    if tipo_declarado != tipo_sistema {
        return tipo_declarado.to_string();
    }
    match tipo_sistema {
        "varchar" | "char" | "varbinary" | "binary" => {
            if max_length < 0 { format!("{tipo_sistema}(max)") }
            else { format!("{tipo_sistema}({max_length})") }
        }
        "nvarchar" | "nchar" => {
            if max_length < 0 { format!("{tipo_sistema}(max)") }
            else { format!("{tipo_sistema}({})", max_length / 2) }
        }
        "decimal" | "numeric" => format!("{tipo_sistema}({precision},{escala})"),
        "datetime2" | "time" | "datetimeoffset" =>
            format!("{tipo_sistema}({escala})"),
        _ => tipo_sistema.to_string(),
    }
}

/// Valores enum de los CHECK de una tabla de SQL Server, por nombre
/// de columna en minúsculas. parent_column_id dice a qué columna
/// pertenece cada restricción de una sola columna; la definición se
/// parsea (IN o cadena de igualdades) y, si no encaja, la columna
/// queda sin enum.
async fn valores_enum_sqlserver(cliente: &mut ClienteSqlServer, tabla: &TablaBd)
    -> Result<std::collections::HashMap<String, Vec<String>>, String>
{
    let filas = consultar_sqlserver(cliente,
        "SELECT c.name, cc.definition \
         FROM sys.check_constraints cc \
         JOIN sys.objects o ON o.object_id = cc.parent_object_id \
         JOIN sys.schemas s ON s.schema_id = o.schema_id \
         JOIN sys.columns c \
           ON c.object_id = o.object_id \
          AND c.column_id = cc.parent_column_id \
         WHERE s.name = @P1 AND o.name = @P2 \
           AND cc.parent_column_id <> 0 AND cc.is_disabled = 0",
        &[&tabla.esquema.as_str(), &tabla.nombre.as_str()],
    ).await?;
    let mut mapa: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for fila in &filas {
        let (Some(columna), Some(definicion)) =
            (fila.get::<&str, _>(0), fila.get::<&str, _>(1)) else { continue };
        let valores = valores_enum_check_sqlserver(definicion, columna);
        if valores.is_empty() { continue; }
        let clave = columna.to_lowercase();
        let actual = mapa.remove(&clave).unwrap_or_default();
        mapa.insert(clave, fusionar_valores_enum(actual, valores));
    }
    Ok(mapa)
}

async fn catalogo_columnas_sqlserver(cliente: &mut ClienteSqlServer, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    // t es el tipo declarado (puede ser un alias definido por el
    // usuario) y st el tipo del sistema que hay debajo, que es el
    // que decide la conversión.
    let filas = consultar_sqlserver(cliente,
        "SELECT c.name, t.name, st.name, c.max_length, c.precision, c.scale, \
                c.is_computed, \
                CAST(CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END AS BIT) \
         FROM sys.columns c \
         JOIN sys.objects o ON o.object_id = c.object_id \
         JOIN sys.schemas s ON s.schema_id = o.schema_id \
         JOIN sys.types t ON t.user_type_id = c.user_type_id \
         JOIN sys.types st ON st.user_type_id = c.system_type_id \
         LEFT JOIN (SELECT ic.object_id, ic.column_id \
                    FROM sys.indexes i \
                    JOIN sys.index_columns ic \
                      ON ic.object_id = i.object_id \
                     AND ic.index_id = i.index_id \
                    WHERE i.is_primary_key = 1 \
                      AND ic.is_included_column = 0) pk \
           ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
         WHERE s.name = @P1 AND o.name = @P2 \
         ORDER BY c.column_id",
        &[&tabla.esquema.as_str(), &tabla.nombre.as_str()],
    ).await?;
    let enums = valores_enum_sqlserver(cliente, tabla).await?;
    Ok(filas.iter().filter_map(|f| {
        let nombre = f.get::<&str, _>(0)?.to_string();
        let tipo_declarado = f.get::<&str, _>(1)?.to_string();
        let tipo_sistema = f.get::<&str, _>(2)?.to_string();
        let max_length: i16 = f.get(3).unwrap_or(0);
        let precision: u8 = f.get(4).unwrap_or(0);
        let escala: u8 = f.get(5).unwrap_or(0);
        let tipo = formato_tipo_sqlserver(
            &tipo_declarado, &tipo_sistema, max_length, precision, escala);
        let mut columna = ColumnaBd::nueva(
            nombre, tipo, tipo_sistema.to_lowercase());
        columna.generada = f.get::<bool, _>(6).unwrap_or(false);
        columna.clave_primaria = f.get::<bool, _>(7).unwrap_or(false);
        columna.valores_enum = enums
            .get(&columna.nombre.to_lowercase()).cloned().unwrap_or_default();
        Some(columna)
    }).collect())
}

fn formatear_fecha_hora(fecha: chrono::NaiveDateTime) -> String {
    use chrono::Timelike;
    let base = fecha.format("%Y-%m-%d %H:%M:%S").to_string();
    let nanos = fecha.time().nanosecond();
    if nanos == 0 {
        base
    } else {
        let fraccion = format!(".{nanos:09}");
        format!("{base}{}", fraccion.trim_end_matches('0'))
    }
}

fn fecha_sqlserver(dias: i64, anio_base: i32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(anio_base, 1, 1).unwrap()
        + chrono::Duration::days(dias)
}

fn hora_sqlserver(incrementos: u64, escala: u8) -> chrono::NaiveTime {
    // Incrementos de 10^-escala segundos (escala máxima 7).
    let nanos = incrementos as i64 * 10i64.pow(9u32.saturating_sub(escala as u32));
    chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        + chrono::Duration::nanoseconds(nanos)
}

/// Conversión genérica por variante: la expresión SELECT ya
/// normalizó casi todo (decimales y fechas llegan como texto), pero
/// así cualquier tipo inesperado también sale con un valor válido.
fn valor_sqlserver(dato: &tiberius::ColumnData<'static>) -> Value {
    use tiberius::ColumnData as D;
    match dato {
        D::U8(Some(v)) => json!(v),
        D::I16(Some(v)) => json!(v),
        D::I32(Some(v)) => json!(v),
        D::I64(Some(v)) => json!(v),
        D::F32(Some(v)) => real_a_json(*v as f64),
        D::F64(Some(v)) => real_a_json(*v),
        D::Bit(Some(v)) => json!(v),
        D::String(Some(v)) => json!(v.as_ref()),
        D::Guid(Some(v)) => json!(v.to_string()),
        D::Binary(Some(v)) => blob_a_string(v, None),
        D::Numeric(Some(n)) => {
            // A mano: el Display de tiberius formatea mal los
            // negativos con parte decimal (p. ej. -1.-25).
            let escala = n.scale() as usize;
            let valor = n.value();
            if escala == 0 {
                json!(valor.to_string())
            } else {
                let digitos = format!("{:0>ancho$}", valor.abs(), ancho = escala + 1);
                let (entero, decimal) = digitos.split_at(digitos.len() - escala);
                json!(format!("{}{entero}.{decimal}",
                              if valor < 0 { "-" } else { "" }))
            }
        }
        D::Xml(Some(v)) => json!(v.to_string()),
        D::DateTime(Some(v)) => {
            // Días desde 1900-01-01 y fragmentos de 1/300 s.
            let fecha = fecha_sqlserver(v.days() as i64, 1900);
            let nanos = v.seconds_fragments() as i64 * 1_000_000_000 / 300;
            let hora = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
                + chrono::Duration::nanoseconds(nanos);
            json!(formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)))
        }
        D::SmallDateTime(Some(v)) => {
            let fecha = fecha_sqlserver(v.days() as i64, 1900);
            let hora = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
                + chrono::Duration::minutes(v.seconds_fragments() as i64);
            json!(formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)))
        }
        D::Time(Some(v)) => {
            use chrono::Timelike;
            let hora = hora_sqlserver(v.increments(), v.scale());
            let base = hora.format("%H:%M:%S").to_string();
            let nanos = hora.nanosecond();
            if nanos == 0 {
                json!(base)
            } else {
                let fraccion = format!(".{nanos:09}");
                json!(format!("{base}{}", fraccion.trim_end_matches('0')))
            }
        }
        D::Date(Some(v)) => {
            json!(fecha_sqlserver(v.days() as i64, 1).format("%Y-%m-%d").to_string())
        }
        D::DateTime2(Some(v)) => {
            let fecha = fecha_sqlserver(v.date().days() as i64, 1);
            let hora = hora_sqlserver(v.time().increments(), v.time().scale());
            json!(formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)))
        }
        D::DateTimeOffset(Some(v)) => {
            let dt = v.datetime2();
            let fecha = fecha_sqlserver(dt.date().days() as i64, 1);
            let hora = hora_sqlserver(dt.time().increments(), dt.time().scale());
            let desplazamiento = v.offset() as i32;
            let signo = if desplazamiento < 0 { "-" } else { "+" };
            let absoluto = desplazamiento.abs();
            json!(format!("{} {signo}{:02}:{:02}",
                formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)),
                absoluto / 60, absoluto % 60))
        }
        _ => Value::Null,
    }
}

async fn listar_tablas_sqlserver(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    let mut cliente = conectar_sqlserver(c).await?;
    catalogo_tablas_sqlserver(&mut cliente, None).await
}

async fn consultar_sqlserver_tabla(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    let mut cliente = conectar_sqlserver(c).await?;
    let tablas = catalogo_tablas_sqlserver(&mut cliente, None).await?;
    let tabla = resolver_tabla("sqlserver", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_sqlserver(&mut cliente, &tabla).await?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let (filtro_sql, parametros) =
        preparar_filtro("sqlserver", &columnas, consulta)?;
    let parametros: Vec<ParametroSqlServer> = parametros.into_iter()
        .map(|(_, valor)| ParametroSqlServer(valor)).collect();
    let referencias: Vec<&dyn tiberius::ToSql> = parametros.iter()
        .map(|p| p as &dyn tiberius::ToSql).collect();
    let filas_total = consultar_sqlserver(
        &mut cliente, &sql_total("sqlserver", &tabla, &filtro_sql),
        &referencias).await?;
    let total = filas_total.first()
        .and_then(|f| f.cells().next())
        .map(|(_, dato)| match valor_sqlserver(dato) {
            Value::Number(n) => n.as_u64().unwrap_or(0),
            _ => 0,
        }).unwrap_or(0);
    let filas_sql = consultar_sqlserver(&mut cliente,
        &sql_consulta("sqlserver", &tabla, &columnas, &orden, consulta,
                      &filtro_sql),
        &referencias).await?;
    let filas = filas_sql.iter().map(|fila| {
        fila.cells().map(|(_, dato)| valor_sqlserver(dato)).collect()
    }).collect();
    Ok(ResultadoConsulta { columnas, filas, total })
}

async fn actualizar_sqlserver(c: &ConexionBd, actualizacion: &ActualizacionFila)
    -> Result<u64, String>
{
    let mut cliente = conectar_sqlserver(c).await?;
    let tablas = catalogo_tablas_sqlserver(&mut cliente, None).await?;
    let tabla = resolver_tabla("sqlserver", &tablas,
                               &actualizacion.esquema, &actualizacion.tabla)?;
    let columnas = catalogo_columnas_sqlserver(&mut cliente, &tabla).await?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let (sql, parametros) =
        preparar_actualizacion("sqlserver", &tabla, &columnas, actualizacion)?;
    let parametros: Vec<ParametroSqlServer> = parametros.into_iter()
        .map(|(_, valor)| ParametroSqlServer(valor)).collect();
    let referencias: Vec<&dyn tiberius::ToSql> = parametros.iter()
        .map(|p| p as &dyn tiberius::ToSql).collect();
    let resultado = cliente.execute(&sql, &referencias).await
        .map_err(|e| format!("SQL Server: {e}"))?;
    Ok(resultado.total())
}

/// Texto obligatorio de una fila de catálogo de SQL Server: si
/// viniera nulo es un error explícito, no una fila descartada en
/// silencio.
fn texto_catalogo_sqlserver(fila: &tiberius::Row, indice: usize)
    -> Result<String, String>
{
    fila.get::<&str, _>(indice).map(|s| s.to_string())
        .ok_or_else(|| "SQL Server: el catálogo devolvió un nombre nulo".to_string())
}

async fn esquema_sqlserver(c: &ConexionBd) -> Result<EsquemaBd, String> {
    let mut cliente = conectar_sqlserver(c).await?;
    let tablas = catalogo_tablas_sqlserver(
        &mut cliente, Some(MAX_TABLAS_ESQUEMA + 1)).await?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas listadas: is_nullable de
    // sys.columns y clave primaria del índice is_primary_key (sin
    // las columnas incluidas de un índice no agrupado, que no
    // forman parte de la clave).
    let filas = consultar_sqlserver(&mut cliente,
        &format!(
            "SELECT TOP ({}) s.name, o.name, c.name, t.name, st.name, \
                    c.max_length, c.precision, c.scale, c.is_nullable, \
                    CAST(CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END AS BIT) \
             FROM sys.columns c \
             JOIN sys.objects o ON o.object_id = c.object_id \
             JOIN sys.schemas s ON s.schema_id = o.schema_id \
             JOIN sys.types t ON t.user_type_id = c.user_type_id \
             JOIN sys.types st ON st.user_type_id = c.system_type_id \
             LEFT JOIN (SELECT ic.object_id, ic.column_id \
                        FROM sys.indexes i \
                        JOIN sys.index_columns ic \
                          ON ic.object_id = i.object_id \
                         AND ic.index_id = i.index_id \
                        WHERE i.is_primary_key = 1 \
                          AND ic.is_included_column = 0) pk \
               ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
             WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
             ORDER BY s.name, o.name, c.column_id",
            MAX_COLUMNAS_ESQUEMA + 1),
        &[],
    ).await?;
    comprobar_limite(filas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Valores enum de los CHECK de una sola columna (IN o cadena de
    // igualdades en la definición), por (esquema, tabla, columna).
    let filas_check = consultar_sqlserver(&mut cliente,
        &format!(
            "SELECT TOP ({}) s.name, o.name, c.name, cc.definition \
             FROM sys.check_constraints cc \
             JOIN sys.objects o ON o.object_id = cc.parent_object_id \
             JOIN sys.schemas s ON s.schema_id = o.schema_id \
             JOIN sys.columns c \
               ON c.object_id = o.object_id \
              AND c.column_id = cc.parent_column_id \
             WHERE o.type = 'U' AND o.is_ms_shipped = 0 \
               AND cc.parent_column_id <> 0 AND cc.is_disabled = 0",
            MAX_COLUMNAS_ESQUEMA + 1),
        &[],
    ).await?;
    comprobar_limite(filas_check.len(), MAX_COLUMNAS_ESQUEMA,
                      "restricciones CHECK")?;
    let mut enums: std::collections::HashMap<(String, String, String),
                                              Vec<String>> =
        std::collections::HashMap::new();
    for f in &filas_check {
        let (Some(esquema), Some(tabla), Some(columna), Some(definicion)) = (
            f.get::<&str, _>(0), f.get::<&str, _>(1),
            f.get::<&str, _>(2), f.get::<&str, _>(3),
        ) else { continue };
        let valores = valores_enum_check_sqlserver(definicion, columna);
        if valores.is_empty() { continue; }
        let clave = (esquema.to_lowercase(), tabla.to_lowercase(),
                     columna.to_lowercase());
        let actual = enums.remove(&clave).unwrap_or_default();
        enums.insert(clave, fusionar_valores_enum(actual, valores));
    }
    let mut columnas: Vec<(String, String, ColumnaEsquema)> =
        Vec::with_capacity(filas.len());
    for f in &filas {
        let esquema = texto_catalogo_sqlserver(f, 0)?;
        let tabla = texto_catalogo_sqlserver(f, 1)?;
        let nombre = texto_catalogo_sqlserver(f, 2)?;
        let valores_enum = enums.get(&(
            esquema.to_lowercase(), tabla.to_lowercase(),
            nombre.to_lowercase())).cloned().unwrap_or_default();
        columnas.push((
            esquema,
            tabla,
            ColumnaEsquema {
                nombre,
                tipo: formato_tipo_sqlserver(
                    &texto_catalogo_sqlserver(f, 3)?,
                    &texto_catalogo_sqlserver(f, 4)?,
                    f.get(5).unwrap_or(0),
                    f.get(6).unwrap_or(0),
                    f.get(7).unwrap_or(0)),
                nullable: f.get::<bool, _>(8).unwrap_or(true),
                clave_primaria: f.get::<bool, _>(9).unwrap_or(false),
                valores_enum,
            },
        ));
    }
    // Claves foráneas: sys.foreign_key_columns da una fila por par
    // de columnas, en orden de la restricción (constraint_column_id).
    let filas = consultar_sqlserver(&mut cliente,
        &format!(
            "SELECT TOP ({}) fk.name, so.name, po.name, pc.name, \
                    sd.name, rd.name, rc.name \
             FROM sys.foreign_keys fk \
             JOIN sys.foreign_key_columns fkc \
               ON fkc.constraint_object_id = fk.object_id \
             JOIN sys.objects po ON po.object_id = fk.parent_object_id \
             JOIN sys.schemas so ON so.schema_id = po.schema_id \
             JOIN sys.columns pc \
               ON pc.object_id = po.object_id \
              AND pc.column_id = fkc.parent_column_id \
             JOIN sys.objects rd ON rd.object_id = fk.referenced_object_id \
             JOIN sys.schemas sd ON sd.schema_id = rd.schema_id \
             JOIN sys.columns rc \
               ON rc.object_id = rd.object_id \
              AND rc.column_id = fkc.referenced_column_id \
             WHERE po.type = 'U' AND po.is_ms_shipped = 0 \
             ORDER BY so.name, po.name, fk.name, fkc.constraint_column_id",
            MAX_RELACIONES_ESQUEMA + 1),
        &[],
    ).await?;
    let mut relaciones: Vec<RelacionBd> = Vec::with_capacity(filas.len());
    for f in &filas {
        relaciones.push(RelacionBd {
            nombre: Some(texto_catalogo_sqlserver(f, 0)?),
            esquema_origen: esquema_opcional(&texto_catalogo_sqlserver(f, 1)?),
            tabla_origen: texto_catalogo_sqlserver(f, 2)?,
            columna_origen: texto_catalogo_sqlserver(f, 3)?,
            esquema_destino: esquema_opcional(&texto_catalogo_sqlserver(f, 4)?),
            tabla_destino: texto_catalogo_sqlserver(f, 5)?,
            columna_destino: texto_catalogo_sqlserver(f, 6)?,
        });
    }
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- SQLite ----------

fn catalogo_tablas_sqlite(bd: &rusqlite::Connection, limite: Option<usize>)
    -> Result<Vec<TablaBd>, String>
{
    let limite_sql = limite.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let mut stmt = bd.prepare(&format!(
        "SELECT type, name FROM sqlite_master \
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY name{limite_sql}"),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let filas = stmt.query_map([], |f| {
        Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?))
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut tablas = Vec::new();
    for fila in filas {
        let (tipo, nombre) = fila.map_err(|e| format!("SQLite: {e}"))?;
        tablas.push(TablaBd {
            nombre,
            esquema: String::new(),
            tipo: tipo_tabla(&tipo),
        });
    }
    Ok(tablas)
}

fn catalogo_columnas_sqlite(bd: &rusqlite::Connection, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    // table_xinfo incluye columnas generadas; hidden=1 son columnas
    // ocultas de tablas virtuales, que no se pueden consultar así.
    // El nombre ya viene validado del catálogo y va citado.
    let sql = format!("PRAGMA table_xinfo({})",
                      citar_identificador("sqlite", &tabla.nombre));
    let mut stmt = bd.prepare(&sql).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas = stmt.query([]).map_err(|e| format!("SQLite: {e}"))?;
    let mut columnas = Vec::new();
    while let Some(fila) = filas.next().map_err(|e| format!("SQLite: {e}"))? {
        let nombre: String = fila.get(1).map_err(|e| format!("SQLite: {e}"))?;
        let tipo: String = fila.get::<_, Option<String>>(2)
            .map_err(|e| format!("SQLite: {e}"))?.unwrap_or_default();
        let pk: i64 = fila.get(5).map_err(|e| format!("SQLite: {e}"))?;
        let oculto: i64 = fila.get(6).map_err(|e| format!("SQLite: {e}"))?;
        if oculto == 1 { continue; }
        let mut columna = ColumnaBd::nueva(
            nombre, tipo.clone(), tipo.to_lowercase());
        columna.clave_primaria = pk > 0;
        columna.generada = oculto >= 2;
        columnas.push(columna);
    }
    drop(filas);
    drop(stmt);
    // Valores enum del CHECK(col IN (...)) del CREATE TABLE (las
    // vistas no tienen).
    if tabla.tipo == "tabla" {
        use rusqlite::OptionalExtension;
        let definicion: Option<Option<String>> = bd.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            rusqlite::params![tabla.nombre],
            |f| f.get(0),
        ).optional().map_err(|e| format!("SQLite: {e}"))?;
        if let Some(Some(definicion)) = definicion {
            let enums = valores_enum_check_sqlite(&definicion);
            for columna in &mut columnas {
                columna.valores_enum = enums
                    .get(&columna.nombre.to_lowercase())
                    .cloned().unwrap_or_default();
            }
        }
    }
    Ok(columnas)
}

fn valor_sqlite(valor: rusqlite::types::ValueRef<'_>, columna: &ColumnaBd) -> Value {
    use rusqlite::types::ValueRef as V;
    match valor {
        V::Null => Value::Null,
        V::Integer(v) => {
            // SQLite no tiene booleanos: una columna declarada
            // BOOLEAN guarda 0/1 y se devuelve como booleano.
            if columna.tipo_base.contains("bool") && (v == 0 || v == 1) {
                json!(v == 1)
            } else {
                json!(v)
            }
        }
        V::Real(v) => real_a_json(v),
        V::Text(bytes) => json!(String::from_utf8_lossy(bytes).into_owned()),
        V::Blob(bytes) => blob_a_string(bytes, Some(bytes.len())),
    }
}

fn listar_tablas_sqlite(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    let bd = abrir_sqlite(c)?;
    catalogo_tablas_sqlite(&bd, None)
}

fn consultar_sqlite(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    let bd = abrir_sqlite(c)?;
    let tablas = catalogo_tablas_sqlite(&bd, None)?;
    let tabla = resolver_tabla("sqlite", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_sqlite(&bd, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let (filtro_sql, parametros) = preparar_filtro("sqlite", &columnas, consulta)?;
    let parametros: Vec<rusqlite::types::Value> = parametros.iter()
        .map(|(_, valor)| parametro_sqlite(valor)).collect();
    let total: i64 = bd.query_row(
        &sql_total("sqlite", &tabla, &filtro_sql),
        rusqlite::params_from_iter(parametros.iter()),
        |f| f.get(0)).map_err(|e| format!("SQLite: {e}"))?;
    let mut stmt = bd.prepare(
        &sql_consulta("sqlite", &tabla, &columnas, &orden, consulta, &filtro_sql),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas_sql = stmt.query(rusqlite::params_from_iter(parametros.iter()))
        .map_err(|e| format!("SQLite: {e}"))?;
    let mut filas = Vec::new();
    while let Some(fila) = filas_sql.next().map_err(|e| format!("SQLite: {e}"))? {
        let mut valores = Vec::with_capacity(columnas.len());
        for (i, columna) in columnas.iter().enumerate() {
            let valor = fila.get_ref(i).map_err(|e| format!("SQLite: {e}"))?;
            valores.push(valor_sqlite(valor, columna));
        }
        filas.push(valores);
    }
    Ok(ResultadoConsulta { columnas, filas, total: total.max(0) as u64 })
}

fn actualizar_sqlite(c: &ConexionBd, actualizacion: &ActualizacionFila)
    -> Result<u64, String>
{
    // Única apertura de escritura de SQLite: solo este task.
    let bd = abrir_sqlite_escritura(c)?;
    let tablas = catalogo_tablas_sqlite(&bd, None)?;
    let tabla = resolver_tabla("sqlite", &tablas,
                               &actualizacion.esquema, &actualizacion.tabla)?;
    let columnas = catalogo_columnas_sqlite(&bd, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let (sql, parametros) =
        preparar_actualizacion("sqlite", &tabla, &columnas, actualizacion)?;
    let parametros: Vec<rusqlite::types::Value> = parametros.iter()
        .map(|(_, valor)| parametro_sqlite(valor)).collect();
    let actualizadas = bd.execute(
        &sql, rusqlite::params_from_iter(parametros.iter()),
    ).map_err(|e| format!("SQLite: {e}"))?;
    Ok(actualizadas as u64)
}

fn esquema_sqlite(c: &ConexionBd) -> Result<EsquemaBd, String> {
    let bd = abrir_sqlite(c)?;
    let tablas = catalogo_tablas_sqlite(&bd, Some(MAX_TABLAS_ESQUEMA + 1))?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas con las funciones pragma
    // del catálogo. hidden = 1 son las columnas ocultas de tablas
    // virtuales, que tampoco se consultan en consultar_tabla_bd;
    // las generadas (2/3) sí van.
    struct FilaColumna {
        tabla: String,
        nombre: String,
        tipo: String,
        notnull: bool,
        /// Posición en la clave primaria (1..n), 0 si no forma parte.
        pk: i64,
    }
    let mut stmt = bd.prepare(&format!(
        "SELECT m.name, p.name, p.type, p.\"notnull\", p.pk \
         FROM sqlite_master m \
         JOIN pragma_table_xinfo(m.name) p \
         WHERE m.type IN ('table', 'view') \
           AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
           AND p.hidden <> 1 \
         ORDER BY m.name, p.cid \
         LIMIT {}", MAX_COLUMNAS_ESQUEMA + 1),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let filas = stmt.query_map([], |f| {
        Ok(FilaColumna {
            tabla: f.get(0)?,
            nombre: f.get(1)?,
            tipo: f.get::<_, Option<String>>(2)?.unwrap_or_default(),
            notnull: f.get::<_, i64>(3)? != 0,
            pk: f.get(4)?,
        })
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas_columna: Vec<FilaColumna> = Vec::new();
    for fila in filas {
        filas_columna.push(fila.map_err(|e| format!("SQLite: {e}"))?);
    }
    comprobar_limite(filas_columna.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Clave primaria de cada tabla en orden, para resolver las
    // claves foráneas que no nombran la columna destino, y tablas
    // cuya única columna de clave es INTEGER (alias del rowid: no
    // puede ser nula aunque pragma diga notnull = 0; en el resto de
    // claves de tablas rowid SQLite sí admite nulos y se respeta lo
    // que dice el catálogo).
    let mut pk_por_tabla: std::collections::HashMap<String, Vec<(i64, String)>> =
        std::collections::HashMap::new();
    for fila in &filas_columna {
        if fila.pk > 0 {
            pk_por_tabla.entry(fila.tabla.clone()).or_default()
                .push((fila.pk, fila.nombre.clone()));
        }
    }
    for pk in pk_por_tabla.values_mut() {
        pk.sort();
    }
    let alias_rowid: std::collections::HashSet<String> = filas_columna.iter()
        .filter(|f| f.pk == 1
            && f.tipo.trim().eq_ignore_ascii_case("INTEGER")
            && pk_por_tabla.get(&f.tabla).map(|pk| pk.len()) == Some(1))
        .map(|f| f.tabla.clone()).collect();
    // Valores enum del CHECK(col IN (...)) de cada CREATE TABLE.
    let mut stmt = bd.prepare(
        "SELECT name, sql FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
    ).map_err(|e| format!("SQLite: {e}"))?;
    let definiciones = stmt.query_map([], |f| {
        Ok((f.get::<_, String>(0)?, f.get::<_, Option<String>>(1)?))
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut enums_por_tabla: std::collections::HashMap<
        String, std::collections::HashMap<String, Vec<String>>> =
        std::collections::HashMap::new();
    for definicion in definiciones {
        let (tabla, sql) = definicion.map_err(|e| format!("SQLite: {e}"))?;
        if let Some(sql) = sql {
            enums_por_tabla.insert(tabla, valores_enum_check_sqlite(&sql));
        }
    }
    drop(stmt);
    let columnas: Vec<(String, String, ColumnaEsquema)> = filas_columna
        .into_iter().map(|f| {
            let nullable = !f.notnull
                && !(f.pk > 0 && alias_rowid.contains(&f.tabla));
            let valores_enum = enums_por_tabla.get(&f.tabla)
                .and_then(|enums| enums.get(&f.nombre.to_lowercase()))
                .cloned().unwrap_or_default();
            (String::new(), f.tabla, ColumnaEsquema {
                nombre: f.nombre,
                tipo: f.tipo,
                nullable,
                clave_primaria: f.pk > 0,
                valores_enum,
            })
        }).collect();
    // Claves foráneas sin nombre ni esquema (null en el contrato),
    // una fila por par de columnas. Si la referencia no nombra la
    // columna destino, es la clave primaria de la tabla destino en
    // la posición seq; si esa tabla no tiene clave primaria (o ni
    // existe, que SQLite permite declarar), el destino es el rowid.
    let mut stmt = bd.prepare(&format!(
        "SELECT m.name, f.seq, f.\"table\", f.\"from\", f.\"to\" \
         FROM sqlite_master m \
         JOIN pragma_foreign_key_list(m.name) f \
         WHERE m.type = 'table' \
           AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY m.name, f.id, f.seq \
         LIMIT {}", MAX_RELACIONES_ESQUEMA + 1),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let filas = stmt.query_map([], |f| {
        Ok((
            f.get::<_, String>(0)?,
            f.get::<_, i64>(1)?,
            f.get::<_, String>(2)?,
            f.get::<_, String>(3)?,
            f.get::<_, Option<String>>(4)?,
        ))
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut relaciones: Vec<RelacionBd> = Vec::new();
    for fila in filas {
        let (tabla_o, seq, tabla_d, columna_o, columna_d) =
            fila.map_err(|e| format!("SQLite: {e}"))?;
        let columna_destino = match columna_d {
            Some(nombre) => nombre,
            None => pk_por_tabla.get(&tabla_d)
                .and_then(|pk| usize::try_from(seq).ok()
                    .and_then(|i| pk.get(i)))
                .map(|(_, nombre)| nombre.clone())
                .unwrap_or_else(|| "rowid".to_string()),
        };
        relaciones.push(RelacionBd {
            nombre: None,
            esquema_origen: None,
            tabla_origen: tabla_o,
            columna_origen: columna_o,
            esquema_destino: None,
            tabla_destino: tabla_d,
            columna_destino,
        });
    }
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- Tasks listar_tablas_bd, consultar_tabla_bd, esquema_bd
// ---------- y actualizar_fila_bd ----------

async fn ejecutar_listar_tablas(conexion: ConexionBd) -> Result<Vec<TablaBd>, String> {
    match conexion.tipo.as_str() {
        "sqlserver" => listar_tablas_sqlserver(&conexion).await,
        _ => {
            // Drivers síncronos: fuera del runtime async para no
            // bloquear el bucle de métricas.
            match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
                "postgresql" => listar_tablas_postgresql(&conexion),
                "mysql" => listar_tablas_mysql(&conexion),
                _ => listar_tablas_sqlite(&conexion),
            }).await {
                Ok(r) => r,
                Err(e) => Err(format!("error interno listando las tablas: {e}")),
            }
        }
    }
}

async fn ejecutar_esquema(conexion: ConexionBd) -> Result<EsquemaBd, String> {
    match conexion.tipo.as_str() {
        "sqlserver" => esquema_sqlserver(&conexion).await,
        _ => match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
            "postgresql" => esquema_postgresql(&conexion),
            "mysql" => esquema_mysql(&conexion),
            _ => esquema_sqlite(&conexion),
        }).await {
            Ok(r) => r,
            Err(e) => Err(format!("error interno leyendo el esquema: {e}")),
        },
    }
}

async fn ejecutar_consultar_tabla(conexion: ConexionBd, consulta: ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    match conexion.tipo.as_str() {
        "sqlserver" => consultar_sqlserver_tabla(&conexion, &consulta).await,
        _ => match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
            "postgresql" => consultar_postgresql(&conexion, &consulta),
            "mysql" => consultar_mysql(&conexion, &consulta),
            _ => consultar_sqlite(&conexion, &consulta),
        }).await {
            Ok(r) => r,
            Err(e) => Err(format!("error interno consultando la tabla: {e}")),
        },
    }
}

async fn ejecutar_actualizar_fila(conexion: ConexionBd,
                                  actualizacion: ActualizacionFila)
    -> Result<u64, String>
{
    match conexion.tipo.as_str() {
        "sqlserver" => actualizar_sqlserver(&conexion, &actualizacion).await,
        _ => match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
            "postgresql" => actualizar_postgresql(&conexion, &actualizacion),
            "mysql" => actualizar_mysql(&conexion, &actualizacion),
            _ => actualizar_sqlite(&conexion, &actualizacion),
        }).await {
            Ok(r) => r,
            Err(e) => Err(format!("error interno actualizando la fila: {e}")),
        },
    }
}

/// Task listar_tablas_bd: tablas (y vistas) de la base de datos del
/// recurso guardado, con su esquema ("" en SQLite).
pub async fn listar_tablas(conexion: ConexionBd) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    match tokio::time::timeout(TIMEOUT_TOTAL, ejecutar_listar_tablas(conexion)).await {
        Ok(Ok(tablas)) => {
            println!("Task listar_tablas_bd ({tipo}): {} tablas.", tablas.len());
            json!({ "ok": true, "tablas": tablas.iter().map(|t| json!({
                "nombre": t.nombre, "esquema": t.esquema,
            })).collect::<Vec<_>>() })
        }
        Ok(Err(e)) => {
            eprintln!("Task listar_tablas_bd ({tipo}): falló el listado.");
            respuesta_error_listar(limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task listar_tablas_bd ({tipo}): tiempo agotado.");
            respuesta_error_listar(limpiar_error(
                "tiempo de espera agotado listando las tablas (8 s)".into(),
                &contrasena))
        }
    }
}

/// Task consultar_tabla_bd: una página de 100 filas de la tabla, de
/// solo lectura, con columnas, total y ordenación validada.
pub async fn consultar_tabla(conexion: ConexionBd, consulta: ConsultaTabla) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    let pagina = consulta.pagina;
    match tokio::time::timeout(
        TIMEOUT_TOTAL, ejecutar_consultar_tabla(conexion, consulta)).await {
        Ok(Ok(resultado)) => {
            println!("Task consultar_tabla_bd ({tipo}): página {pagina}, \
                      {} filas de {} en total.",
                     resultado.filas.len(), resultado.total);
            json!({
                "ok": true,
                "columnas": resultado.columnas.iter().map(|c| json!({
                    "nombre": c.nombre, "tipo": c.tipo,
                })).collect::<Vec<_>>(),
                "filas": resultado.filas,
                "total": resultado.total,
                "pagina": pagina,
                "por_pagina": POR_PAGINA,
            })
        }
        Ok(Err(e)) => {
            eprintln!("Task consultar_tabla_bd ({tipo}): falló la consulta.");
            respuesta_error_consultar_pagina(pagina, limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task consultar_tabla_bd ({tipo}): tiempo agotado.");
            respuesta_error_consultar_pagina(pagina, limpiar_error(
                "tiempo de espera agotado consultando la tabla (8 s)".into(),
                &contrasena))
        }
    }
}

/// Task esquema_bd: esquema completo de la base de datos del
/// recurso guardado (tablas/vistas con sus columnas y las
/// relaciones de clave foránea), de solo lectura y con los mismos
/// timeouts que el resto de tasks de base de datos.
pub async fn esquema(conexion: ConexionBd) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    match tokio::time::timeout(TIMEOUT_TOTAL, ejecutar_esquema(conexion)).await {
        Ok(Ok(esquema)) => {
            println!("Task esquema_bd ({tipo}): {} tablas/vistas, {} relaciones.",
                     esquema.tablas.len(), esquema.relaciones.len());
            json!({
                "ok": true,
                "tablas": esquema.tablas.iter().map(|t| json!({
                    "nombre": t.nombre,
                    "esquema": t.esquema,
                    "tipo": t.tipo,
                    "columnas": t.columnas.iter().map(|c| json!({
                        "nombre": c.nombre,
                        "tipo": c.tipo,
                        "nullable": c.nullable,
                        "clave_primaria": c.clave_primaria,
                        "valores_enum": c.valores_enum,
                    })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "relaciones": esquema.relaciones.iter().map(|r| json!({
                    "nombre": r.nombre,
                    "tabla_origen": r.tabla_origen,
                    "esquema_origen": r.esquema_origen,
                    "columna_origen": r.columna_origen,
                    "tabla_destino": r.tabla_destino,
                    "esquema_destino": r.esquema_destino,
                    "columna_destino": r.columna_destino,
                })).collect::<Vec<_>>(),
            })
        }
        Ok(Err(e)) => {
            eprintln!("Task esquema_bd ({tipo}): falló la lectura del esquema.");
            respuesta_error_esquema(limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task esquema_bd ({tipo}): tiempo agotado.");
            respuesta_error_esquema(limpiar_error(
                "tiempo de espera agotado leyendo el esquema (8 s)".into(),
                &contrasena))
        }
    }
}

pub fn respuesta_error_actualizar(error: String) -> Value {
    json!({ "ok": false, "error": error })
}

/// Task actualizar_fila_bd: UPDATE de la fila identificada por la
/// clave con los cambios dados, todo parametrizado y validado
/// contra el catálogo. Es el único task que escribe en la base de
/// datos del cliente (conexión de escritura solo aquí). Devuelve
/// cuántas filas se actualizaron; los valores de clave/cambios no
/// se registran en el log.
pub async fn actualizar_fila(conexion: ConexionBd,
                             actualizacion: ActualizacionFila) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    match tokio::time::timeout(
        TIMEOUT_TOTAL, ejecutar_actualizar_fila(conexion, actualizacion)).await {
        Ok(Ok(actualizadas)) => {
            println!("Task actualizar_fila_bd ({tipo}): \
                      {actualizadas} filas actualizadas.");
            json!({ "ok": true, "actualizadas": actualizadas })
        }
        Ok(Err(e)) => {
            eprintln!("Task actualizar_fila_bd ({tipo}): falló la actualización.");
            respuesta_error_actualizar(limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task actualizar_fila_bd ({tipo}): tiempo agotado.");
            respuesta_error_actualizar(limpiar_error(
                "tiempo de espera agotado actualizando la fila (8 s)".into(),
                &contrasena))
        }
    }
}
// ---------- Query SELECT programada ----------
//
// Una query escrita por el usuario que el agente corre solo, en
// cada ciclo o cada X segundos, sobre un recurso guardado. La
// query y las credenciales viven solo en este agente. Defensa en
// dos capas, pedidas por David: (1) validar que es un SELECT (una
// sola sentencia SELECT o WITH … SELECT, sin palabras de escritura
// ni DDL fuera de cadenas/comentarios) y (2) ejecutarla dentro de
// una transacción de solo lectura con ROLLBACK siempre, nunca
// COMMIT, para que un UPDATE colado no se ejecute nunca aunque
// pasara la validación. PostgreSQL además abre la sesión en solo
// lectura y SQLite el fichero en solo lectura, como el resto.

/// Tope de filas/columnas del resultado que se guarda y viaja en
/// el ciclo para Estadísticas (se lee una fila más para saber si
/// hay truncado).
const QUERY_MAX_FILAS: usize = 50;
const QUERY_MAX_COLUMNAS: usize = 20;
const QUERY_MAX_CELDA: usize = 500;
const QUERY_MAX_TEXTO: usize = 20_000;

/// Palabras que nunca pueden aparecer en una query programada
/// fuera de cadenas, identificadores citados y comentarios.
const QUERY_PROHIBIDAS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "CREATE",
    "DROP", "ALTER", "TRUNCATE", "GRANT", "REVOKE", "CALL", "EXEC",
    "EXECUTE", "COPY", "VACUUM", "ANALYZE", "REINDEX", "CLUSTER",
    "COMMENT", "INTO", "LOCK", "UNLOCK", "SET", "USE", "PRAGMA",
    "ATTACH", "DETACH", "LOAD", "OUTFILE", "DUMPFILE", "HANDLER",
    "DO", "BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT", "RELEASE",
    "START", "TRANSACTION", "NEXTVAL", "SETVAL", "DBLINK",
    "LO_EXPORT", "LO_IMPORT", "PG_SLEEP", "SLEEP", "BENCHMARK",
    "GET_LOCK", "RELEASE_LOCK", "XP_CMDSHELL", "OPENROWSET",
    "OPENDATASOURCE", "BULK", "BACKUP", "RESTORE", "SHUTDOWN",
    "KILL", "CHECKPOINT", "LISTEN", "NOTIFY", "DISCARD", "DEALLOCATE",
    "PREPARE", "DECLARE", "FETCH", "MOVE", "CLOSE", "REFRESH",
];

/// Valida que la query es un único SELECT (o WITH … SELECT) y
/// devuelve el texto listo para ejecutar (sin el «;» final).
/// Tokeniza saltando comentarios (-- y /* */), cadenas ('…' con
/// '' y \'), identificadores citados ("…", `…`, […]) y cadenas
/// dollar-quoted de PostgreSQL ($tag$…$tag$): dentro de eso puede
/// aparecer cualquier palabra sin que cuente.
pub fn validar_query_select(query: &str) -> Result<String, String> {
    let texto = query.trim();
    if texto.is_empty() {
        return Err("escribe la query SELECT que quieres programar".into());
    }
    if texto.len() > QUERY_MAX_TEXTO {
        return Err("la query es demasiado larga (máx. 20 KB)".into());
    }
    let chars: Vec<char> = texto.chars().collect();
    let mut palabras: Vec<String> = Vec::new();
    let mut punto_y_coma: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // Comentario de línea y de bloque.
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' { i += 1; }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            let mut nivel = 1;
            while i < chars.len() && nivel > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    nivel += 1; i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    nivel -= 1; i += 2;
                } else { i += 1; }
            }
            continue;
        }
        // Cadena o identificador citado: se salta entero.
        if matches!(c, '\'' | '"' | '`' | '[') {
            let cierre = if c == '[' { ']' } else { c };
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && c == '\'' {
                    i += 2;
                    continue;
                }
                if chars[i] == cierre {
                    // '' / "" / `` / ]] dentro es el carácter escapado.
                    if chars.get(i + 1) == Some(&cierre) { i += 2; continue; }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Dollar-quoting de PostgreSQL: $tag$…$tag$.
        if c == '$' {
            let mut j = i + 1;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if chars.get(j) == Some(&'$') {
                let etiqueta: String = chars[i..=j].iter().collect();
                let resto: String = chars[j + 1..].iter().collect();
                match resto.find(&etiqueta) {
                    Some(pos) => {
                        i = j + 1 + resto[..pos].chars().count()
                            + etiqueta.chars().count();
                        continue;
                    }
                    None => {
                        return Err("la query tiene una cadena sin cerrar".into());
                    }
                }
            }
            i += 1;
            continue;
        }
        if c == ';' {
            punto_y_coma.push(i);
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric()
                    || chars[j] == '_' || chars[j] == '$') {
                j += 1;
            }
            palabras.push(chars[i..j].iter().collect::<String>()
                .to_ascii_uppercase());
            i = j;
            continue;
        }
        i += 1;
    }
    // Un solo «;» y solo al final (tras él, solo espacios).
    for &pos in &punto_y_coma {
        if chars[pos + 1..].iter().any(|c| !c.is_whitespace()) {
            return Err("solo se permite una sentencia SELECT, \
                        sin «;» separando varias".into());
        }
    }
    let Some(primera) = palabras.first() else {
        return Err("escribe la query SELECT que quieres programar".into());
    };
    if primera != "SELECT" && primera != "WITH" {
        return Err("solo se permiten queries SELECT (o WITH … SELECT); \
                    nada de INSERT, UPDATE, DELETE ni DDL".into());
    }
    if primera == "WITH" && !palabras.iter().any(|p| p == "SELECT") {
        return Err("el WITH tiene que terminar en un SELECT".into());
    }
    for palabra in &palabras {
        if QUERY_PROHIBIDAS.contains(&palabra.as_str()) {
            return Err(format!(
                "la query contiene «{}», que no se permite en una \
                 query programada de solo lectura",
                palabra.to_lowercase()));
        }
    }
    Ok(texto.trim_end_matches(';').trim().to_string())
}

/// Celda de texto con tope para el resultado guardado/viajero.
fn celda_query(valor: Value) -> Value {
    match valor {
        Value::String(t) if t.chars().count() > QUERY_MAX_CELDA => {
            json!(format!("{}…",
                t.chars().take(QUERY_MAX_CELDA).collect::<String>()))
        }
        otra => otra,
    }
}

/// Recorta el resultado a los topes y monta el JSON final.
fn resultado_query(columnas: Vec<String>, filas: Vec<Vec<Value>>)
    -> Result<Value, String>
{
    let truncada = filas.len() > QUERY_MAX_FILAS
        || columnas.len() > QUERY_MAX_COLUMNAS;
    let columnas: Vec<String> = columnas.into_iter()
        .take(QUERY_MAX_COLUMNAS)
        .map(|c| c.chars().take(120).collect()).collect();
    let total = filas.len().min(QUERY_MAX_FILAS);
    let filas: Vec<Vec<Value>> = filas.into_iter().take(QUERY_MAX_FILAS)
        .map(|fila| fila.into_iter().take(QUERY_MAX_COLUMNAS)
            .map(celda_query).collect())
        .collect();
    Ok(json!({
        "ok": true,
        "columnas": columnas,
        "filas": filas,
        "filas_total": total,
        "truncada": truncada,
    }))
}

fn query_postgresql(c: &ConexionBd, sql: &str) -> Result<Value, String> {
    let mut cliente = conectar_postgresql(c)?;
    // Transacción de solo lectura y rollback siempre: nunca commit.
    let mut tx = cliente.build_transaction().read_only(true).start()
        .map_err(|e| error_postgres(&e))?;
    let mensajes = tx.simple_query(sql);
    let resultado = mensajes.map(|mensajes| {
        let mut columnas: Vec<String> = Vec::new();
        let mut filas: Vec<Vec<Value>> = Vec::new();
        for mensaje in mensajes {
            match mensaje {
                postgres::SimpleQueryMessage::RowDescription(cols) => {
                    columnas = cols.iter()
                        .map(|col| col.name().to_string()).collect();
                }
                postgres::SimpleQueryMessage::Row(fila) => {
                    if filas.len() <= QUERY_MAX_FILAS {
                        filas.push((0..fila.len()).map(|i| {
                            match fila.get(i) {
                                Some(v) => json!(v),
                                None => Value::Null,
                            }
                        }).collect());
                    }
                }
                postgres::SimpleQueryMessage::CommandComplete(_) => {}
                _ => {}
            }
        }
        (columnas, filas)
    }).map_err(|e| error_postgres(&e));
    let _ = tx.rollback();
    let (columnas, filas) = resultado?;
    resultado_query(columnas, filas)
}

fn valor_mysql_generico(valor: mysql::Value) -> Value {
    use mysql::Value as V;
    match valor {
        V::NULL => Value::Null,
        V::Int(v) => json!(v),
        V::UInt(v) => json!(v),
        V::Float(v) => real_a_json(v as f64),
        V::Double(v) => real_a_json(v),
        V::Date(anio, mes, dia, hora, minuto, segundo, micros) => {
            json!(format!("{anio:04}-{mes:02}-{dia:02} \
                           {hora:02}:{minuto:02}:{segundo:02}{}",
                          fraccion_micros(micros)))
        }
        V::Time(negativo, dias, hora, minuto, segundo, micros) => {
            let horas = dias * 24 + hora as u32;
            json!(format!("{}{horas:02}:{minuto:02}:{segundo:02}{}",
                          if negativo { "-" } else { "" },
                          fraccion_micros(micros)))
        }
        V::Bytes(bytes) => match std::str::from_utf8(&bytes) {
            Ok(t) => json!(t),
            Err(_) => blob_a_string(&bytes, None),
        },
    }
}

fn query_mysql(c: &ConexionBd, sql: &str) -> Result<Value, String> {
    use mysql::prelude::Queryable;
    let mut conn = conectar_mysql(c)?;
    // Transacción READ ONLY y rollback siempre: nunca commit. Un
    // UPDATE colado dentro de una transacción de solo lectura lo
    // rechaza el propio motor, y el rollback deshace lo demás.
    let opciones = mysql::TxOpts::default();
    opciones.set_access_mode(Some(mysql::AccessMode::ReadOnly));
    let mut tx = conn.start_transaction(opciones)
        .map_err(|e| format!("MySQL: {e}"))?;
    let resultado = (|| -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
        let mut resultado = tx.query_iter(sql)
            .map_err(|e| format!("MySQL: {e}"))?;
        let columnas: Vec<String> = resultado.columns().as_ref().iter()
            .map(|col| col.name_str().into_owned()).collect();
        let mut filas: Vec<Vec<Value>> = Vec::new();
        for fila in &mut resultado {
            let fila = fila.map_err(|e| format!("MySQL: {e}"))?;
            if filas.len() <= QUERY_MAX_FILAS {
                filas.push(fila.unwrap().into_iter()
                    .map(valor_mysql_generico).collect());
            }
        }
        drop(resultado);
        Ok((columnas, filas))
    })();
    let _ = tx.rollback();
    let (columnas, filas) = resultado?;
    resultado_query(columnas, filas)
}

async fn query_sqlserver(c: &ConexionBd, sql: &str)
    -> Result<Value, String>
{
    let mut cliente = conectar_sqlserver(c).await?;
    // SQL Server no tiene transacción de solo lectura: la
    // protección es la validación SELECT (sin INTO ni FOR UPDATE
    // ni CTE con escritura), el timeout y el rollback siempre,
    // nunca commit. Si BEGIN falla no se ejecuta la query.
    cliente.execute("BEGIN TRANSACTION", &[]).await
        .map_err(|e| format!("SQL Server: {e}"))?;
    let resultado = async {
        let filas_sql = consultar_sqlserver(&mut cliente, sql, &[]).await?;
        let columnas: Vec<String> = filas_sql.first()
            .map(|f| f.columns().iter()
                .map(|col| col.name().to_string()).collect())
            .unwrap_or_default();
        let filas: Vec<Vec<Value>> = filas_sql.iter()
            .take(QUERY_MAX_FILAS + 1)
            .map(|fila| fila.cells()
                .map(|(_, dato)| valor_sqlserver(dato)).collect())
            .collect();
        Ok::<_, String>((columnas, filas))
    }.await;
    // Rollback pase lo que pase con la query.
    let _ = cliente.execute("ROLLBACK TRANSACTION", &[]).await;
    let (columnas, filas) = resultado?;
    resultado_query(columnas, filas)
}

fn valor_sqlite_generico(valor: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef as V;
    match valor {
        V::Null => Value::Null,
        V::Integer(v) => json!(v),
        V::Real(v) => real_a_json(v),
        V::Text(bytes) => json!(String::from_utf8_lossy(bytes).into_owned()),
        V::Blob(bytes) => blob_a_string(bytes, Some(bytes.len())),
    }
}

fn query_sqlite(c: &ConexionBd, sql: &str) -> Result<Value, String> {
    // Fichero en solo lectura y, aun así, transacción con rollback
    // siempre, como en el resto de motores.
    let bd = abrir_sqlite(c)?;
    bd.execute_batch("BEGIN").map_err(|e| format!("SQLite: {e}"))?;
    let resultado = (|| -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
        let mut stmt = bd.prepare(sql)
            .map_err(|e| format!("SQLite: {e}"))?;
        let columnas: Vec<String> = stmt.column_names().iter()
            .map(|n| n.to_string()).collect();
        let mut filas_sql = stmt.query([])
            .map_err(|e| format!("SQLite: {e}"))?;
        let mut filas: Vec<Vec<Value>> = Vec::new();
        while let Some(fila) = filas_sql.next()
            .map_err(|e| format!("SQLite: {e}"))? {
            if filas.len() > QUERY_MAX_FILAS { break; }
            let mut valores = Vec::with_capacity(columnas.len());
            for i in 0..columnas.len() {
                let valor = fila.get_ref(i)
                    .map_err(|e| format!("SQLite: {e}"))?;
                valores.push(valor_sqlite_generico(valor));
            }
            filas.push(valores);
        }
        Ok((columnas, filas))
    })();
    let _ = bd.execute_batch("ROLLBACK");
    let (columnas, filas) = resultado?;
    resultado_query(columnas, filas)
}

/// Ejecuta una query programada ya validada (se revalida aquí) en
/// transacción de solo lectura con rollback siempre. Devuelve el
/// resultado acotado {ok, columnas, filas, filas_total, truncada}
/// o {ok:false, error} sin la contraseña.
pub async fn ejecutar_query_select(conexion: ConexionBd, query: String)
    -> Value
{
    let sql = match validar_query_select(&query) {
        Ok(sql) => sql,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let contrasena = conexion.contrasena.clone();
    let trabajo = async move {
        match conexion.tipo.as_str() {
            "sqlserver" => query_sqlserver(&conexion, &sql).await,
            _ => {
                let c = conexion.clone();
                match tokio::task::spawn_blocking(move || {
                    match c.tipo.as_str() {
                        "postgresql" => query_postgresql(&c, &sql),
                        "mysql" => query_mysql(&c, &sql),
                        _ => query_sqlite(&c, &sql),
                    }
                }).await {
                    Ok(r) => r,
                    Err(e) => Err(format!("error interno ejecutando la query: {e}")),
                }
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(20), trabajo).await {
        Ok(Ok(resultado)) => resultado,
        Ok(Err(e)) => json!({ "ok": false,
            "error": limpiar_error(e, &contrasena) }),
        Err(_) => json!({ "ok": false,
            "error": "tiempo de espera agotado ejecutando la query (20 s)" }),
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

    /// Base de datos SQLite temporal real con 250 filas y un recurso
    /// guardado en el SQLite local (en memoria) que apunta a ella.
    fn recurso_sqlite_temporal() -> (rusqlite::Connection, String, std::path::PathBuf) {
        let ruta = std::env::temp_dir().join(format!(
            "farant-test-consulta-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch(
                "CREATE TABLE personas (
                    id INTEGER PRIMARY KEY,
                    nombre TEXT,
                    saldo REAL,
                    activo BOOLEAN,
                    datos BLOB,
                    creado TEXT,
                    estado TEXT NOT NULL DEFAULT 'pendiente'
                        CHECK (estado IN ('pendiente', 'en curso', 'hecho'))
                 );
                 CREATE TABLE otra (id INTEGER);",
            ).unwrap();
            let mut stmt = bd.prepare(
                "INSERT INTO personas (id, nombre, saldo, activo, datos, creado)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)").unwrap();
            for i in 1..=250i64 {
                let datos: Option<Vec<u8>> = if i == 1 {
                    Some(vec![0xde, 0xad, 0xbe, 0xef])
                } else if i == 2 {
                    Some(vec![0xab; 100])
                } else {
                    None
                };
                stmt.execute(rusqlite::params![
                    i,
                    if i == 3 { None } else { Some(format!("persona-{i:03}")) },
                    i as f64 + 0.5,
                    i % 2,
                    datos,
                    "2026-12-19 16:40:00",
                ]).unwrap();
            }
        }
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174001".to_string();
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Temporal",
                          "ruta": ruta.to_string_lossy() }
        }));
        assert_eq!(r["ok"], true, "{r}");
        (local, id, ruta)
    }

    async fn consultar(local: &rusqlite::Connection, comando: Value) -> Value {
        let consulta = consulta_desde_json(&comando).unwrap();
        let conexion = cargar_recurso(local, &comando).unwrap();
        consultar_tabla(conexion, consulta).await
    }

    async fn actualizar(local: &rusqlite::Connection, comando: Value) -> Value {
        let actualizacion = actualizacion_desde_json(&comando).unwrap();
        let conexion = cargar_recurso(local, &comando).unwrap();
        actualizar_fila(conexion, actualizacion).await
    }

    /// Base de datos SQLite temporal con el SQL dado y un recurso
    /// guardado que apunta a ella.
    fn recurso_sqlite_con_sql(sql: &str)
        -> (rusqlite::Connection, String, std::path::PathBuf)
    {
        let ruta = std::env::temp_dir().join(format!(
            "farant-test-sql-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch(sql).unwrap();
        }
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174004".to_string();
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Temporal",
                          "ruta": ruta.to_string_lossy() }
        }));
        assert_eq!(r["ok"], true, "{r}");
        (local, id, ruta)
    }

    #[tokio::test]
    async fn listar_tablas_sqlite_y_recurso_inexistente() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = listar_tablas(conexion).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["tablas"], json!([
            { "nombre": "otra", "esquema": "" },
            { "nombre": "personas", "esquema": "" },
        ]));
        // Recurso que no existe: error claro, sin credenciales.
        let e = match cargar_recurso(&local, &json!({
            "recurso_id": "123e4567-e89b-12d3-a456-426614174099"
        })) {
            Ok(_) => panic!("un recurso inexistente debe dar error"),
            Err(e) => e,
        };
        assert!(e.contains("no existe"), "{e}");
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_sqlite_pagina_y_tipos() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        // Primera página: 100 filas, total 250, orden por defecto
        // por la primera columna (id ascendente).
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "esquema": "", "pagina": 1,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 250);
        assert_eq!(r["pagina"], 1);
        assert_eq!(r["por_pagina"], 100);
        assert_eq!(r["columnas"][0], json!({ "nombre": "id", "tipo": "INTEGER" }));
        assert_eq!(r["columnas"][1], json!({ "nombre": "nombre", "tipo": "TEXT" }));
        let filas = r["filas"].as_array().unwrap();
        assert_eq!(filas.len(), 100);
        assert_eq!(filas[0][0], 1);
        assert_eq!(filas[0][1], "persona-001");
        assert_eq!(filas[0][2], 1.5);
        assert_eq!(filas[0][3], true);
        assert_eq!(filas[0][4], "0xdeadbeef");
        assert_eq!(filas[0][5], "2026-12-19 16:40:00");
        // Blob largo: hexadecimal truncado con el total.
        assert!(filas[1][4].as_str().unwrap().ends_with("… (100 bytes)"),
                "{}", filas[1][4]);
        assert_eq!(filas[1][3], false);
        // Nulo tal cual.
        assert_eq!(filas[2][1], Value::Null);
        assert_eq!(filas[99][0], 100);
        // Última página: 50 filas.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 3,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        let filas = r["filas"].as_array().unwrap();
        assert_eq!(filas.len(), 50);
        assert_eq!(filas[0][0], 201);
        assert_eq!(filas[49][0], 250);
        // Página más allá del final: vacía, con el total correcto.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 99,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["filas"].as_array().unwrap().len(), 0);
        assert_eq!(r["total"], 250);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_sqlite_orden_asc_y_desc() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "orden_columna": "nombre", "orden_direccion": "desc",
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        let filas = r["filas"].as_array().unwrap();
        assert_eq!(filas[0][1], "persona-250");
        assert_eq!(filas[99][1], "persona-151");
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "orden_columna": "id", "orden_direccion": "asc",
        })).await;
        assert_eq!(r["filas"][0][0], 1);
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "orden_columna": "id", "orden_direccion": "desc",
        })).await;
        assert_eq!(r["filas"][0][0], 250);
        assert_eq!(r["filas"][99][0], 151);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_rechaza_tabla_y_columna_invalidas() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        // Tabla inexistente y tabla con inyección: rechazadas contra
        // el catálogo, sin ejecutar nada.
        for tabla in ["no_existe", "personas; DROP TABLE personas",
                      "personas\" OR \"1\"=\"1"] {
            let r = consultar(&local, json!({
                "recurso_id": id, "tabla": tabla, "pagina": 1,
            })).await;
            assert_eq!(r["ok"], false, "{tabla}: {r}");
            assert!(r["error"].as_str().unwrap().contains("no existe"), "{r}");
        }
        // Columna de orden inexistente o con inyección.
        for columna in ["no_existe", "id; DROP TABLE personas", "id DESC"] {
            let r = consultar(&local, json!({
                "recurso_id": id, "tabla": "personas", "pagina": 1,
                "orden_columna": columna, "orden_direccion": "asc",
            })).await;
            assert_eq!(r["ok"], false, "{columna}: {r}");
            assert!(r["error"].as_str().unwrap().contains("no existe"), "{r}");
        }
        // La tabla sigue ahí y completa tras los intentos.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 250);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_sqlite_filtro() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        // Igualdad por texto: una fila, y el total es el filtrado.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "nombre", "filtro_valor": "persona-010",
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 1);
        assert_eq!(r["filas"][0][0], 10);
        // Booleano sobre columna BOOLEAN: los impares, paginados.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 2,
            "filtro_columna": "activo", "filtro_valor": true,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 125);
        assert_eq!(r["filas"].as_array().unwrap().len(), 25);
        assert_eq!(r["filas"][0][0], 201);
        // Null es IS NULL (solo la fila 3 no tiene nombre).
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "nombre", "filtro_valor": null,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 1);
        assert_eq!(r["filas"][0][0], 3);
        // Número sobre la clave y enum del CHECK: todas pendientes.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "id", "filtro_valor": 7,
        })).await;
        assert_eq!(r["total"], 1, "{r}");
        assert_eq!(r["filas"][0][6], "pendiente");
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "estado", "filtro_valor": "pendiente",
        })).await;
        assert_eq!(r["total"], 250, "{r}");
        // Valor fuera del enum y columna inexistente: error claro.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "estado", "filtro_valor": "archivado",
        })).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("pendiente"), "{r}");
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "id; DROP TABLE personas", "filtro_valor": 1,
        })).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("no existe"), "{r}");
        // El valor va parametrizado: la inyección no casa con nada.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "nombre",
            "filtro_valor": "persona-001' OR '1'='1",
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 0);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn actualizar_fila_sqlite() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        // Actualización válida con tipos mezclados y enum del CHECK.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "personas",
            "clave": { "id": 1 },
            "cambios": { "nombre": "Ana", "saldo": 99.5,
                         "activo": false, "estado": "en curso" },
        })).await;
        assert_eq!(r, json!({ "ok": true, "actualizadas": 1 }), "{r}");
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "filtro_columna": "id", "filtro_valor": 1,
        })).await;
        assert_eq!(r["filas"][0][1], "Ana", "{r}");
        assert_eq!(r["filas"][0][2], 99.5);
        assert_eq!(r["filas"][0][3], false);
        assert_eq!(r["filas"][0][6], "en curso");
        // Enum fuera de los valores: error y la fila no cambia.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "personas",
            "clave": { "id": 1 }, "cambios": { "estado": "archivado" },
        })).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("pendiente"), "{r}");
        // Poner a null y clave que no casa: 0 actualizadas, sin error.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "personas",
            "clave": { "id": 2 }, "cambios": { "nombre": null },
        })).await;
        assert_eq!(r, json!({ "ok": true, "actualizadas": 1 }), "{r}");
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "personas",
            "clave": { "id": 9999 }, "cambios": { "nombre": "Nadie" },
        })).await;
        assert_eq!(r, json!({ "ok": true, "actualizadas": 0 }), "{r}");
        // La clave debe incluir la clave primaria completa.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "personas",
            "clave": { "nombre": "Ana" }, "cambios": { "saldo": 1 },
        })).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap()
                .contains("clave primaria completa"), "{r}");
        // Columnas inexistentes en clave o cambios, y tabla falsa.
        for comando in [
            json!({ "recurso_id": id, "tabla": "personas",
                    "clave": { "id": 1, "no_existe": 1 },
                    "cambios": { "saldo": 1 } }),
            json!({ "recurso_id": id, "tabla": "personas",
                    "clave": { "id": 1 },
                    "cambios": { "saldo; DROP TABLE personas": 1 } }),
            json!({ "recurso_id": id, "tabla": "no_existe",
                    "clave": { "id": 1 }, "cambios": { "saldo": 1 } }),
        ] {
            let r = actualizar(&local, comando).await;
            assert_eq!(r["ok"], false, "{r}");
            assert!(r["error"].as_str().unwrap().contains("no existe"), "{r}");
        }
        // Valor parametrizado: se guarda tal cual, sin ejecutar nada.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "personas",
            "clave": { "id": 3 },
            "cambios": { "nombre": "x'; DROP TABLE personas; --" },
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
        })).await;
        assert_eq!(r["total"], 250, "{r}");
        assert_eq!(r["filas"][2][1], "x'; DROP TABLE personas; --");
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn actualizar_fila_sqlite_sin_pk_compuesta_y_vista() {
        let (local, id, ruta) = recurso_sqlite_con_sql(
            "CREATE TABLE grupos (grupo TEXT, valor INTEGER);
             INSERT INTO grupos VALUES ('a', 1), ('a', 2), ('b', 3);
             CREATE TABLE compuesta (
                a INTEGER, b TEXT, dato TEXT, PRIMARY KEY (a, b));
             INSERT INTO compuesta VALUES (1, 'x', 'uno'), (1, 'y', 'dos');
             CREATE VIEW v_grupos AS SELECT grupo, valor FROM grupos;");
        // Sin clave primaria, la clave puede casar con varias filas.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "grupos",
            "clave": { "grupo": "a" }, "cambios": { "valor": 10 },
        })).await;
        assert_eq!(r, json!({ "ok": true, "actualizadas": 2 }), "{r}");
        // Clave primaria compuesta: hacen falta las dos columnas.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "compuesta",
            "clave": { "a": 1 }, "cambios": { "dato": "nuevo" },
        })).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("faltan: b"), "{r}");
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "compuesta",
            "clave": { "a": 1, "b": "y" }, "cambios": { "dato": "nuevo" },
        })).await;
        assert_eq!(r, json!({ "ok": true, "actualizadas": 1 }), "{r}");
        // Una vista no se actualiza.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "v_grupos",
            "clave": { "grupo": "a" }, "cambios": { "valor": 0 },
        })).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("vista"), "{r}");
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn esquema_sqlite_enum_check() {
        let (local, id, ruta) = recurso_sqlite_con_sql(
            "CREATE TABLE pedidos (
                id INTEGER PRIMARY KEY,
                estado TEXT NOT NULL DEFAULT 'pendiente'
                    CHECK (estado IN ('pendiente', 'en curso', 'hecho')),
                prioridad TEXT CHECK (\"prioridad\" IN ('baja','alta')
                                      OR prioridad IS NULL),
                canal TEXT,
                nota TEXT,
                CHECK (canal IN ('web', 'tienda')),
                CHECK (nota NOT IN ('x', 'y'))
             );");
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = esquema(conexion).await;
        assert_eq!(r["ok"], true, "{r}");
        let columnas = r["tablas"][0]["columnas"].as_array().unwrap();
        let valores = |nombre: &str| columnas.iter()
            .find(|c| c["nombre"] == nombre).unwrap()["valores_enum"].clone();
        assert_eq!(valores("estado"),
                   json!(["pendiente", "en curso", "hecho"]));
        assert_eq!(valores("prioridad"), json!(["baja", "alta"]));
        assert_eq!(valores("canal"), json!(["web", "tienda"]));
        // NOT IN no es un enum y el resto tampoco.
        assert_eq!(valores("nota"), json!([]));
        assert_eq!(valores("id"), json!([]));
        let _ = std::fs::remove_file(&ruta);
    }

    #[test]
    fn valores_enum_parseo_mysql_y_sqlserver() {
        assert_eq!(valores_enum_mysql("enum('a','b,c','d''e','f\\'g')"),
                   ["a", "b,c", "d'e", "f'g"]);
        assert_eq!(valores_enum_mysql("ENUM('x')"), ["x"]);
        assert!(valores_enum_mysql("set('a','b')").is_empty());
        assert!(valores_enum_mysql("varchar(50)").is_empty());
        assert!(valores_enum_mysql("enum('a',2)").is_empty());
        // SQL Server: IN con prefijo N y cadena de igualdades.
        assert_eq!(
            valores_enum_check_sqlserver(
                "([estado] IN (N'pendiente',N'hecho'))", "estado"),
            ["pendiente", "hecho"]);
        assert_eq!(
            valores_enum_check_sqlserver(
                "([estado]='pendiente' OR [estado]='hecho' \
                  OR [estado] IS NULL)", "Estado"),
            ["pendiente", "hecho"]);
        assert!(valores_enum_check_sqlserver(
            "([importe]>(0))", "importe").is_empty());
        assert!(valores_enum_check_sqlserver(
            "([estado]<>'archivado')", "estado").is_empty());
        // SQLite: varios CHECK se intersectan y el texto entre
        // comillas no casa como patrón.
        let mapa = valores_enum_check_sqlite(
            "CREATE TABLE t (e TEXT CHECK(e IN ('a','b','c')), \
             CHECK(e IN ('b','c','d')), x TEXT DEFAULT 'CHECK(e IN (''z''))')");
        assert_eq!(mapa["e"], ["b", "c"]);
    }

    #[test]
    fn convertir_valor_segun_columna() {
        let col = |tipo: &str, base: &str| ColumnaBd::nueva(
            "c".into(), tipo.into(), base.into());
        // Booleano de cada motor y sus formas aceptadas.
        assert!(matches!(convertir_valor(
            "postgresql", &col("boolean", "boolean"), &json!(true), true),
            Ok(ValorParam::Bool(true))));
        assert!(matches!(convertir_valor(
            "mysql", &col("tinyint(1)", "tinyint"), &json!(0), true),
            Ok(ValorParam::Bool(false))));
        assert!(convertir_valor(
            "sqlserver", &col("bit", "bit"), &json!("quizá"), true).is_err());
        // Entero, decimal como texto sin perder precisión y real.
        assert!(matches!(convertir_valor(
            "postgresql", &col("integer", "integer"), &json!("42"), true),
            Ok(ValorParam::Entero(42))));
        assert!(convertir_valor(
            "postgresql", &col("integer", "integer"), &json!(1.5), true).is_err());
        match convertir_valor("mysql", &col("decimal(22,2)", "decimal"),
                              &json!("12345678901234567890.10"), true) {
            Ok(ValorParam::Texto(s)) => {
                assert_eq!(s, "12345678901234567890.10")
            }
            otro => panic!("decimal debe viajar como texto: {otro:?}"),
        }
        assert!(matches!(convertir_valor(
            "sqlserver", &col("float", "float"), &json!(2), true),
            Ok(ValorParam::Real(v)) if v == 2.0));
        // Enum: validado en cambios/filtro, libre en la clave.
        let mut enum_col = col("estado", "user-defined");
        enum_col.valores_enum = vec!["a".into(), "b".into()];
        assert!(convertir_valor("postgresql", &enum_col, &json!("c"), true)
                .is_err());
        assert!(convertir_valor("postgresql", &enum_col, &json!("c"), false)
                .is_ok());
        // JSON como objeto y blob 0x; objeto en texto, error.
        assert!(matches!(convertir_valor(
            "postgresql", &col("jsonb", "jsonb"), &json!({ "x": 1 }), true),
            Ok(ValorParam::Texto(_))));
        assert!(matches!(convertir_valor(
            "sqlite", &col("BLOB", "blob"), &json!("0xdead"), true),
            Ok(ValorParam::Bytes(b)) if b == [0xde, 0xad]));
        assert!(convertir_valor(
            "sqlite", &col("TEXT", "text"), &json!({ "x": 1 }), true).is_err());
        assert!(matches!(convertir_valor(
            "sqlite", &col("TEXT", "text"), &Value::Null, true),
            Ok(ValorParam::Nulo)));
    }

    #[test]
    fn consulta_parametros_invalidos() {
        assert!(consulta_desde_json(&json!({ "tabla": "t", "pagina": 0 })).is_err());
        assert!(consulta_desde_json(&json!({ "tabla": "t", "pagina": -1 })).is_err());
        assert!(consulta_desde_json(&json!({ "tabla": "t", "pagina": "x" })).is_err());
        assert!(consulta_desde_json(&json!({ "pagina": 1 })).is_err());
        assert!(consulta_desde_json(&json!({
            "tabla": "t", "orden_columna": "id",
            "orden_direccion": "asc; DROP TABLE t",
        })).is_err());
        let c = consulta_desde_json(&json!({ "tabla": "t" })).unwrap();
        assert_eq!(c.pagina, 1);
        assert_eq!(c.orden_direccion, "asc");
        assert!(c.orden_columna.is_none());
        assert!(c.filtro.is_none());
        // Filtro: columna y valor van juntos; null es IS NULL y un
        // objeto/array no es un valor de filtro válido.
        assert!(consulta_desde_json(&json!({
            "tabla": "t", "filtro_valor": 1 })).is_err());
        assert!(consulta_desde_json(&json!({
            "tabla": "t", "filtro_columna": "id" })).is_err());
        assert!(consulta_desde_json(&json!({
            "tabla": "t", "filtro_columna": "id",
            "filtro_valor": { "x": 1 } })).is_err());
        let c = consulta_desde_json(&json!({
            "tabla": "t", "filtro_columna": "id", "filtro_valor": null,
        })).unwrap();
        assert_eq!(c.filtro, Some(("id".to_string(), Value::Null)));
    }

    #[test]
    fn actualizacion_parametros_invalidos() {
        assert!(actualizacion_desde_json(&json!({
            "clave": { "id": 1 }, "cambios": { "nombre": "x" } })).is_err());
        assert!(actualizacion_desde_json(&json!({
            "tabla": "t", "clave": {}, "cambios": { "nombre": "x" } })).is_err());
        assert!(actualizacion_desde_json(&json!({
            "tabla": "t", "clave": { "id": 1 }, "cambios": {} })).is_err());
        assert!(actualizacion_desde_json(&json!({
            "tabla": "t", "clave": { "id": 1 } })).is_err());
        assert!(actualizacion_desde_json(&json!({
            "tabla": "t", "clave": [1], "cambios": { "nombre": "x" } })).is_err());
        let a = actualizacion_desde_json(&json!({
            "tabla": "t", "esquema": "public",
            "clave": { "id": 1 }, "cambios": { "nombre": null },
        })).unwrap();
        assert_eq!(a.clave, vec![("id".to_string(), json!(1))]);
        assert_eq!(a.cambios, vec![("nombre".to_string(), Value::Null)]);
    }

    #[test]
    fn citar_identificadores_por_dialecto() {
        assert_eq!(citar_identificador("postgresql", "mi\"tabla"), "\"mi\"\"tabla\"");
        assert_eq!(citar_identificador("sqlite", "personas"), "\"personas\"");
        assert_eq!(citar_identificador("mysql", "mi`tabla"), "`mi``tabla`");
        assert_eq!(citar_identificador("sqlserver", "mi]tabla"), "[mi]]tabla]");
    }

    #[test]
    fn resolver_tabla_esquemas() {
        let tablas = vec![
            TablaBd { nombre: "pedidos".into(), esquema: "public".into(), tipo: "tabla".into() },
            TablaBd { nombre: "pedidos".into(), esquema: "archivo".into(), tipo: "tabla".into() },
            TablaBd { nombre: "clientes".into(), esquema: "public".into(), tipo: "tabla".into() },
        ];
        // Único sin esquema, y con esquema exacto.
        assert_eq!(resolver_tabla("postgresql", &tablas, "", "clientes")
                   .unwrap().esquema, "public");
        assert_eq!(resolver_tabla("postgresql", &tablas, "archivo", "pedidos")
                   .unwrap().esquema, "archivo");
        // Ambiguo sin esquema y pareja inexistente.
        assert!(resolver_tabla("postgresql", &tablas, "", "pedidos").is_err());
        assert!(resolver_tabla("postgresql", &tablas, "public", "no_existe").is_err());
        assert!(resolver_tabla("postgresql", &tablas, "otro", "clientes").is_err());
    }

    #[test]
    fn blob_truncado_y_reales_especiales() {
        assert_eq!(blob_a_string(&[0xde, 0xad], Some(2)), json!("0xdead"));
        let largo = blob_a_string(&vec![0xab; 65], None);
        assert!(largo.as_str().unwrap().ends_with("… (truncado)"), "{largo}");
        assert_eq!(real_a_json(1.5), json!(1.5));
        assert_eq!(real_a_json(f64::NAN), json!("NaN"));
        assert_eq!(real_a_json(f64::INFINITY), json!("Infinity"));
    }

    #[test]
    fn valor_mysql_tipos() {
        let col = |tipo: &str, base: &str| ColumnaBd::nueva(
            "c".into(), tipo.into(), base.into());
        assert_eq!(valor_mysql(mysql::Value::Int(1), &col("tinyint(1)", "tinyint")),
                   json!(true));
        assert_eq!(valor_mysql(mysql::Value::Int(2), &col("tinyint(1)", "tinyint")),
                   json!(2));
        assert_eq!(valor_mysql(mysql::Value::Bytes(vec![1]), &col("bit(1)", "bit")),
                   json!(true));
        // Decimal como texto, sin perder precisión.
        assert_eq!(valor_mysql(
            mysql::Value::Bytes(b"12345678901234567890.10".to_vec()),
            &col("decimal(22,2)", "decimal")),
            json!("12345678901234567890.10"));
        assert_eq!(valor_mysql(
            mysql::Value::Date(2026, 12, 19, 16, 40, 5, 123000),
            &col("datetime", "datetime")),
            json!("2026-12-19 16:40:05.123"));
        assert_eq!(valor_mysql(
            mysql::Value::Date(2026, 12, 19, 0, 0, 0, 0), &col("date", "date")),
            json!("2026-12-19"));
    }

    #[tokio::test]
    async fn esquema_sqlite_completo() {
        let ruta = std::env::temp_dir().join(format!(
            "farant-test-esquema-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch(
                "CREATE TABLE padre (
                    a INTEGER, b TEXT NOT NULL, importe REAL,
                    PRIMARY KEY (b, a));
                 CREATE TABLE hijo (
                    id INTEGER PRIMARY KEY, nombre TEXT NOT NULL,
                    padre_b TEXT, padre_a INTEGER,
                    FOREIGN KEY (padre_b, padre_a) REFERENCES padre);
                 CREATE TABLE simple (
                    id INTEGER PRIMARY KEY, codigo TEXT UNIQUE);
                 CREATE TABLE enlace (
                    id INTEGER PRIMARY KEY,
                    simple_id INTEGER REFERENCES simple(id),
                    padre_a INTEGER, padre_b TEXT,
                    FOREIGN KEY (padre_a, padre_b) REFERENCES padre(a, b));
                 CREATE TABLE sinpk (valor TEXT);
                 CREATE TABLE huerfana (
                    id INTEGER PRIMARY KEY,
                    ref_id INTEGER REFERENCES sinpk,
                    ext_id INTEGER REFERENCES no_existe(id));
                 CREATE VIEW v_hijo AS SELECT id, nombre FROM hijo;",
            ).unwrap();
        }
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174003";
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Esquema",
                          "ruta": ruta.to_string_lossy() }
        }));
        assert_eq!(r["ok"], true, "{r}");
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = esquema(conexion).await;
        assert_eq!(r["ok"], true, "{r}");
        // Todas las tablas y la vista, sin esquema (null en SQLite).
        let nombres: Vec<&str> = r["tablas"].as_array().unwrap().iter()
            .map(|t| t["nombre"].as_str().unwrap()).collect();
        assert_eq!(nombres, ["enlace", "hijo", "huerfana", "padre",
                             "simple", "sinpk", "v_hijo"]);
        for tabla in r["tablas"].as_array().unwrap() {
            assert_eq!(tabla["esquema"], Value::Null, "{tabla}");
            assert_eq!(tabla["tipo"],
                       if tabla["nombre"] == "v_hijo" { "vista" } else { "tabla" });
        }
        let tabla = |nombre: &str| r["tablas"].as_array().unwrap().iter()
            .find(|t| t["nombre"] == nombre).unwrap().clone();
        // Clave primaria compuesta: ambas columnas marcadas; «a» es
        // nullable según el catálogo (SQLite lo admite en claves
        // compuestas de tablas rowid) y «b» no.
        assert_eq!(tabla("padre")["columnas"], json!([
            { "nombre": "a", "tipo": "INTEGER", "nullable": true,
              "clave_primaria": true, "valores_enum": [] },
            { "nombre": "b", "tipo": "TEXT", "nullable": false,
              "clave_primaria": true, "valores_enum": [] },
            { "nombre": "importe", "tipo": "REAL", "nullable": true,
              "clave_primaria": false, "valores_enum": [] },
        ]));
        // INTEGER PRIMARY KEY es alias del rowid: no nullable aunque
        // pragma diga notnull = 0.
        assert_eq!(tabla("hijo")["columnas"][0], json!(
            { "nombre": "id", "tipo": "INTEGER", "nullable": false,
              "clave_primaria": true, "valores_enum": [] }));
        assert_eq!(tabla("hijo")["columnas"][1], json!(
            { "nombre": "nombre", "tipo": "TEXT", "nullable": false,
              "clave_primaria": false, "valores_enum": [] }));
        // La vista trae sus columnas, sin clave primaria.
        assert_eq!(tabla("v_hijo")["columnas"], json!([
            { "nombre": "id", "tipo": "INTEGER", "nullable": true,
              "clave_primaria": false, "valores_enum": [] },
            { "nombre": "nombre", "tipo": "TEXT", "nullable": true,
              "clave_primaria": false, "valores_enum": [] },
        ]));
        // Relaciones: una fila por par, sin nombre ni esquemas; la
        // compuesta implícita se resuelve contra la clave primaria
        // destino en su orden (b, a), la explícita tal cual, la que
        // apunta a una tabla sin clave primaria va al rowid y la que
        // apunta a una tabla inexistente se conserva.
        let mut relaciones: Vec<Value> =
            r["relaciones"].as_array().unwrap().clone();
        relaciones.sort_by_key(|rel| rel.to_string());
        let mut esperadas = vec![
            json!({ "nombre": null, "tabla_origen": "hijo",
                    "esquema_origen": null, "columna_origen": "padre_b",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "b" }),
            json!({ "nombre": null, "tabla_origen": "hijo",
                    "esquema_origen": null, "columna_origen": "padre_a",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "a" }),
            json!({ "nombre": null, "tabla_origen": "enlace",
                    "esquema_origen": null, "columna_origen": "simple_id",
                    "tabla_destino": "simple", "esquema_destino": null,
                    "columna_destino": "id" }),
            json!({ "nombre": null, "tabla_origen": "enlace",
                    "esquema_origen": null, "columna_origen": "padre_a",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "a" }),
            json!({ "nombre": null, "tabla_origen": "enlace",
                    "esquema_origen": null, "columna_origen": "padre_b",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "b" }),
            json!({ "nombre": null, "tabla_origen": "huerfana",
                    "esquema_origen": null, "columna_origen": "ref_id",
                    "tabla_destino": "sinpk", "esquema_destino": null,
                    "columna_destino": "rowid" }),
            json!({ "nombre": null, "tabla_origen": "huerfana",
                    "esquema_origen": null, "columna_origen": "ext_id",
                    "tabla_destino": "no_existe", "esquema_destino": null,
                    "columna_destino": "id" }),
        ];
        esperadas.sort_by_key(|rel| rel.to_string());
        assert_eq!(relaciones, esperadas);
        // Recurso inexistente: la respuesta de error lleva las dos
        // listas vacías.
        let e = match cargar_recurso(&local, &json!({
            "recurso_id": "123e4567-e89b-12d3-a456-426614174099"
        })) {
            Ok(_) => panic!("un recurso inexistente debe dar error"),
            Err(e) => e,
        };
        let r = respuesta_error_esquema(e);
        assert_eq!(r["ok"], false);
        assert_eq!(r["tablas"], json!([]));
        assert_eq!(r["relaciones"], json!([]));
        let _ = std::fs::remove_file(&ruta);
    }

    #[test]
    fn montar_esquema_limites_y_origen_desconocido() {
        let tabla = |nombre: String| TablaBd {
            nombre, esquema: "public".into(), tipo: "tabla".into(),
        };
        let columna = |nombre: String| ColumnaEsquema {
            nombre, tipo: "integer".into(),
            nullable: true, clave_primaria: false, valores_enum: Vec::new(),
        };
        let relacion = |origen: &str, destino: &str| RelacionBd {
            nombre: Some("fk".into()),
            tabla_origen: origen.into(),
            esquema_origen: Some("public".into()),
            columna_origen: "id".into(),
            tabla_destino: destino.into(),
            esquema_destino: Some("public".into()),
            columna_destino: "id".into(),
        };
        // Superar cualquier límite es un error claro, no un truncado.
        let muchas_tablas: Vec<TablaBd> = (0..=MAX_TABLAS_ESQUEMA)
            .map(|i| tabla(format!("t{i}"))).collect();
        let e = montar_esquema(muchas_tablas, Vec::new(), Vec::new())
            .err().unwrap();
        assert!(e.contains("límite") && e.contains("truncado"), "{e}");
        let muchas_columnas: Vec<(String, String, ColumnaEsquema)> =
            (0..=MAX_COLUMNAS_ESQUEMA)
                .map(|i| ("public".into(), "t".into(), columna(format!("c{i}"))))
                .collect();
        let e = montar_esquema(vec![tabla("t".into())], muchas_columnas, Vec::new())
            .err().unwrap();
        assert!(e.contains("límite") && e.contains("truncado"), "{e}");
        let muchas_relaciones: Vec<RelacionBd> = (0..=MAX_RELACIONES_ESQUEMA)
            .map(|_| relacion("t", "t")).collect();
        let e = montar_esquema(vec![tabla("t".into())], Vec::new(),
                               muchas_relaciones).err().unwrap();
        assert!(e.contains("límite") && e.contains("truncado"), "{e}");
        // Columna o relación con origen no listado: error explícito.
        let e = montar_esquema(
            vec![tabla("t".into())],
            vec![("public".into(), "otra".into(), columna("id".into()))],
            Vec::new()).err().unwrap();
        assert!(e.contains("no listada"), "{e}");
        let e = montar_esquema(vec![tabla("t".into())], Vec::new(),
                               vec![relacion("otra", "t")]).err().unwrap();
        assert!(e.contains("no listada"), "{e}");
        // El destino sí puede quedar fuera de la lista.
        let esquema = montar_esquema(vec![tabla("t".into())], Vec::new(),
                                     vec![relacion("t", "fuera")]).unwrap();
        assert_eq!(esquema.relaciones.len(), 1);
        assert_eq!(esquema.tablas[0].esquema.as_deref(), Some("public"));
    }

    #[test]
    fn formato_tipos_esquema() {
        assert_eq!(formato_tipo_postgresql(
            "character varying", "varchar", Some(2), None, None),
            "character varying(2)");
        assert_eq!(formato_tipo_postgresql(
            "numeric", "numeric", None, Some(10), Some(2)), "numeric(10,2)");
        assert_eq!(formato_tipo_postgresql(
            "ARRAY", "_int4", None, None, None), "integer[]");
        assert_eq!(formato_tipo_postgresql(
            "ARRAY", "_text", None, None, None), "text[]");
        assert_eq!(formato_tipo_sqlserver("nvarchar", "nvarchar", 100, 0, 0),
                   "nvarchar(50)");
        assert_eq!(formato_tipo_sqlserver("varchar", "varchar", -1, 0, 0),
                   "varchar(max)");
        assert_eq!(formato_tipo_sqlserver("decimal", "decimal", 9, 10, 2),
                   "decimal(10,2)");
        assert_eq!(formato_tipo_sqlserver("mi_alias", "int", 4, 10, 0),
                   "mi_alias");
        assert_eq!(tipo_tabla("VIEW"), "vista");
        assert_eq!(tipo_tabla("V "), "vista");
        assert_eq!(tipo_tabla("BASE TABLE"), "tabla");
        assert_eq!(tipo_tabla("table"), "tabla");
    }

    // Listado, consulta y esquema contra servidores reales, solo a
    // mano con --ignored y FARANT_TEST_<MOTOR>_CONTRASENA +
    // _BASE_DATOS (y _HOST/_PUERTO/_USUARIO si no son los de por
    // defecto). Consulta la tabla de _TABLA/_ESQUEMA si se indican;
    // si no, la primera del listado.
    async fn listar_tablas_real(prefijo: &str, tipo: &str) {
        let Some(mut conexion_json) = conexion_desde_entorno(prefijo, tipo)
            else { return };
        let Ok(base_datos) = std::env::var(format!("{prefijo}_BASE_DATOS"))
            else { return };
        conexion_json["base_datos"] = json!(base_datos);
        let contrasena = conexion_json["contrasena"].as_str()
            .unwrap_or_default().to_string();
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174002";
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id, "conexion": conexion_json,
        }));
        assert_eq!(r["ok"], true, "{r}");
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = listar_tablas(conexion).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        let tablas = r["tablas"].as_array().unwrap();
        println!("tablas ({tipo}): {tablas:?}");
        let (tabla, esquema) = match std::env::var(format!("{prefijo}_TABLA")) {
            Ok(t) => (t, std::env::var(format!("{prefijo}_ESQUEMA"))
                      .unwrap_or_default()),
            Err(_) => match tablas.first() {
                Some(t) => (t["nombre"].as_str().unwrap().to_string(),
                            t["esquema"].as_str().unwrap().to_string()),
                None => return,
            },
        };
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": tabla, "esquema": esquema, "pagina": 1,
        })).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert_eq!(r["por_pagina"], 100);
        let total = r["total"].as_u64().unwrap();
        assert_eq!(r["filas"].as_array().unwrap().len() as u64, total.min(100));
        println!("consulta ({tipo}) {esquema}.{tabla}: columnas={} total={total} \
                  primera_fila={}", r["columnas"], r["filas"][0]);
        // Esquema completo: las mismas tablas/vistas que el listado,
        // cada una con sus columnas, y las relaciones; sin que la
        // contraseña aparezca en la respuesta.
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        // super:: porque «esquema» local es el esquema de la tabla.
        let r = super::esquema(conexion).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        if !contrasena.is_empty() {
            assert!(!r.to_string().contains(&contrasena),
                    "la contraseña no debe salir en esquema_bd");
        }
        let tablas_esquema = r["tablas"].as_array().unwrap();
        assert_eq!(tablas_esquema.len(), tablas.len(),
                   "esquema_bd debe listar lo mismo que listar_tablas_bd: {r}");
        for (listada, en_esquema) in tablas.iter().zip(tablas_esquema) {
            assert_eq!(en_esquema["nombre"], listada["nombre"]);
            assert_eq!(en_esquema["esquema"], listada["esquema"]);
            assert!(matches!(en_esquema["tipo"].as_str(),
                             Some("tabla") | Some("vista")), "{en_esquema}");
            for columna in en_esquema["columnas"].as_array().unwrap() {
                assert!(columna["nombre"].is_string(), "{columna}");
                assert!(columna["tipo"].is_string(), "{columna}");
                assert!(columna["nullable"].is_boolean(), "{columna}");
                assert!(columna["clave_primaria"].is_boolean(), "{columna}");
                assert!(columna["valores_enum"].is_array(), "{columna}");
            }
        }
        for relacion in r["relaciones"].as_array().unwrap() {
            for campo in ["tabla_origen", "columna_origen",
                          "tabla_destino", "columna_destino"] {
                assert!(relacion[campo].is_string(), "{relacion}");
            }
        }
        println!("esquema ({tipo}): {} tablas/vistas, {} relaciones: {}",
                 tablas_esquema.len(),
                 r["relaciones"].as_array().unwrap().len(),
                 serde_json::to_string_pretty(&r).unwrap());
    }

    #[tokio::test]
    #[ignore]
    async fn listar_tablas_postgresql_real() {
        listar_tablas_real("FARANT_TEST_PG", "postgresql").await;
    }

    #[tokio::test]
    #[ignore]
    async fn listar_tablas_mysql_real() {
        listar_tablas_real("FARANT_TEST_MYSQL", "mysql").await;
    }

    #[tokio::test]
    #[ignore]
    async fn listar_tablas_sqlserver_real() {
        listar_tablas_real("FARANT_TEST_SQLSERVER", "sqlserver").await;
    }

    #[test]
    fn postgresql_texto_castea_pasando_por_text() {
        // Con $1::uuid el servidor infiere el parámetro como uuid y
        // el driver no serializa texto contra ese tipo («error
        // serializing parameter» al filtrar por una FK uuid); el
        // doble cast deja el parámetro como text. Igual para
        // numeric, fechas, json y enums en el SET.
        let texto = ValorParam::Texto("x".into());
        for (tipo_base, tipo_cast) in [
            ("uuid", "uuid"),
            ("numeric", "numeric"),
            ("date", "date"),
            ("timestamp with time zone", "timestamp with time zone"),
            ("jsonb", "jsonb"),
            ("array", "integer[]"),
        ] {
            let mut columna = ColumnaBd::nueva(
                "c".into(), tipo_base.into(), tipo_base.into());
            columna.tipo_cast = tipo_cast.into();
            assert_eq!(
                condicion_igualdad("postgresql", &columna, &texto, 1),
                format!("\"c\" = $1::text::{tipo_cast}"));
            assert_eq!(
                asignacion("postgresql", &columna, &texto, 2),
                format!("\"c\" = $2::text::{tipo_cast}"));
        }
        // Enum (user-defined): en el WHERE se compara como texto y
        // en el SET se castea pasando por text.
        let mut columna = ColumnaBd::nueva(
            "estado".into(), "estado_enum".into(), "user-defined".into());
        columna.tipo_cast = "\"public\".\"estado_enum\"".into();
        assert_eq!(
            condicion_igualdad("postgresql", &columna, &texto, 1),
            "\"estado\"::text = $1");
        assert_eq!(
            asignacion("postgresql", &columna, &texto, 1),
            "\"estado\" = $1::text::\"public\".\"estado_enum\"");
        // Texto de verdad: sin cast.
        let columna = ColumnaBd::nueva(
            "nombre".into(), "text".into(), "text".into());
        assert_eq!(
            condicion_igualdad("postgresql", &columna, &texto, 1),
            "\"nombre\" = $1");
    }

    /// Regresión del «error serializing parameter 0» al pulsar «Ver»
    /// en una FK uuid (alertas.server_id → servidores.id): filtro y
    /// clave/cambios con uuid, numeric, timestamptz, jsonb y enum
    /// contra un PostgreSQL real. Crea y borra sus tablas; solo a
    /// mano con --ignored y FARANT_TEST_PG_* + _BASE_DATOS.
    #[tokio::test]
    #[ignore]
    async fn postgresql_filtro_uuid_real() {
        let Some(mut conexion_json) =
            conexion_desde_entorno("FARANT_TEST_PG", "postgresql")
            else { return };
        let Ok(base_datos) = std::env::var("FARANT_TEST_PG_BASE_DATOS")
            else { return };
        conexion_json["base_datos"] = json!(base_datos);
        let conexion = ConexionBd::desde_json(&conexion_json).unwrap();
        let servidor = "86ff4909-958f-418d-83d5-23486e5e922c";
        let conexion_setup = conexion.clone();
        tokio::task::spawn_blocking(move || {
            let conexion = conexion_setup;
            let mut cliente =
                conectar_postgresql_escritura(&conexion).unwrap();
            cliente.batch_execute(
                "DROP TABLE IF EXISTS farant_test_alertas; \
                 DROP TABLE IF EXISTS farant_test_servidores; \
                 DROP TYPE IF EXISTS farant_test_estado; \
                 CREATE TYPE farant_test_estado AS ENUM ('activo','pausado'); \
                 CREATE TABLE farant_test_servidores (\
                   id uuid PRIMARY KEY, nombre text, \
                   precio numeric(10,2), creado timestamptz, \
                   datos jsonb, estado farant_test_estado); \
                 CREATE TABLE farant_test_alertas (\
                   id uuid PRIMARY KEY, \
                   server_id uuid REFERENCES farant_test_servidores(id));",
            ).unwrap();
            cliente.execute(
                "INSERT INTO farant_test_servidores VALUES \
                 ($1::text::uuid, 'AWS', 12.50, \
                  '2026-12-19T10:00:00Z'::text::timestamptz, \
                  '{\"a\":1}'::text::jsonb, 'activo'::text::farant_test_estado), \
                 ('11111111-1111-1111-1111-111111111111'::text::uuid, \
                  'Otro', 1, now(), '{}'::text::jsonb, \
                  'pausado'::text::farant_test_estado)",
                &[&servidor],
            ).unwrap();
            cliente.execute(
                "INSERT INTO farant_test_alertas VALUES \
                 ('22222222-2222-2222-2222-222222222222'::text::uuid, \
                  $1::text::uuid)",
                &[&servidor],
            ).unwrap();
        }).await.unwrap();
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174003";
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id, "conexion": conexion_json,
        }));
        assert_eq!(r["ok"], true, "{r}");
        // El caso de la captura: «Ver» filtra servidores por su id.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "farant_test_servidores",
            "esquema": "public", "pagina": 1,
            "filtro_columna": "id", "filtro_valor": servidor,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 1, "{r}");
        // Y alertas por la FK uuid.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "farant_test_alertas",
            "esquema": "public", "pagina": 1,
            "filtro_columna": "server_id", "filtro_valor": servidor,
        })).await;
        assert_eq!(r["total"], 1, "{r}");
        // Filtros de texto contra numeric/timestamptz/jsonb/enum.
        for (columna, valor) in [
            ("precio", "12.50"),
            ("creado", "2026-12-19T10:00:00Z"),
            ("datos", "{\"a\": 1}"),
            ("estado", "activo"),
        ] {
            let r = consultar(&local, json!({
                "recurso_id": id, "tabla": "farant_test_servidores",
                "esquema": "public", "pagina": 1,
                "filtro_columna": columna, "filtro_valor": valor,
            })).await;
            assert_eq!(r["total"], 1, "{columna}: {r}");
        }
        // Actualizar con clave uuid y cambios de esos tipos.
        let r = actualizar(&local, json!({
            "recurso_id": id, "tabla": "farant_test_servidores",
            "esquema": "public",
            "clave": { "id": servidor },
            "cambios": { "precio": "99.99", "estado": "pausado",
                         "datos": "{\"b\":2}" },
        })).await;
        assert_eq!(r, json!({ "ok": true, "actualizadas": 1 }), "{r}");
        tokio::task::spawn_blocking(move || {
            let mut cliente =
                conectar_postgresql_escritura(&conexion).unwrap();
            cliente.batch_execute(
                "DROP TABLE farant_test_alertas; \
                 DROP TABLE farant_test_servidores; \
                 DROP TYPE farant_test_estado;",
            ).unwrap();
        }).await.unwrap();
    }
    #[test]
    fn query_select_validacion() {
        assert!(validar_query_select("SELECT 1").is_ok());
        assert!(validar_query_select(" select id from t where x='delete from t'; ").is_ok());
        assert!(validar_query_select(
            "WITH a AS (SELECT 1 AS n) SELECT n FROM a").is_ok());
        assert!(validar_query_select(
            "SELECT * FROM t -- update t set x=1\nWHERE id=1").is_ok());
        assert!(validar_query_select(
            "SELECT \"update\" FROM t").is_ok());
        for mala in [
            "UPDATE t SET x=1",
            "DELETE FROM t",
            "INSERT INTO t VALUES (1)",
            "SELECT 1; DELETE FROM t",
            "WITH a AS (DELETE FROM t RETURNING id) SELECT * FROM a",
            "SELECT * INTO nueva FROM t",
            "SELECT * FROM t FOR UPDATE",
            "DROP TABLE t",
            "SELECT pg_sleep(5)",
            "",
            "-- solo un comentario",
        ] {
            assert!(validar_query_select(mala).is_err(), "{mala}");
        }
    }

    #[tokio::test]
    async fn query_select_sqlite_y_update_rechazado() {
        let ruta = std::env::temp_dir()
            .join(format!("farant-test-query-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch(
                "CREATE TABLE t (id INTEGER, nombre TEXT); \
                 INSERT INTO t VALUES (1, 'uno'), (2, 'dos');").unwrap();
        }
        let conexion = ConexionBd {
            tipo: "sqlite".into(),
            ruta: ruta.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let r = ejecutar_query_select(
            conexion.clone(), "SELECT id, nombre FROM t ORDER BY id".into()).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["columnas"], json!(["id", "nombre"]));
        assert_eq!(r["filas"], json!([[1, "uno"], [2, "dos"]]));
        // Un UPDATE colado se rechaza en la validación y no toca nada.
        let r = ejecutar_query_select(
            conexion.clone(), "UPDATE t SET nombre='x'".into()).await;
        assert_eq!(r["ok"], false, "{r}");
        let r = ejecutar_query_select(
            conexion, "SELECT nombre FROM t WHERE id=1".into()).await;
        assert_eq!(r["filas"], json!([["uno"]]), "{r}");
        let _ = std::fs::remove_file(&ruta);
    }
}

/// Métricas de los puntos de monitorización de PostgreSQL: una sola
/// conexión de solo lectura reutilizando el recurso guardado (el
/// indicado o el primer recurso PostgreSQL). Devuelve un objeto
/// punto_id -> valor (número o null si no aplica, p. ej. lag sin
/// réplicas). Los contadores acumulados (deadlocks) viajan crudos;
/// la tasa la calcula el marco de puntos.
pub fn puntos_postgresql(bd: &rusqlite::Connection,
                         recurso_id: Option<&str>)
    -> Result<Value, String>
{
    use rusqlite::OptionalExtension;
    asegurar_tabla_recursos(bd)?;
    let fila = match recurso_id.filter(|r| !r.trim().is_empty()) {
        Some(id) => bd.query_row(
            "SELECT nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta \
             FROM recursos_bd WHERE id=?1 AND tipo='postgresql'",
            rusqlite::params![id],
            |f| Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                    f.get::<_, String>(2)?, f.get::<_, Option<i64>>(3)?,
                    f.get::<_, String>(4)?, f.get::<_, String>(5)?,
                    f.get::<_, String>(6)?, f.get::<_, String>(7)?)),
        ).optional().map_err(|e| format!("no se pudo leer el recurso: {e}"))?,
        None => bd.query_row(
            "SELECT nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta \
             FROM recursos_bd WHERE tipo='postgresql' ORDER BY nombre, id LIMIT 1",
            [],
            |f| Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                    f.get::<_, String>(2)?, f.get::<_, Option<i64>>(3)?,
                    f.get::<_, String>(4)?, f.get::<_, String>(5)?,
                    f.get::<_, String>(6)?, f.get::<_, String>(7)?)),
        ).optional().map_err(|e| format!("no se pudo leer el recurso: {e}"))?,
    };
    let (nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta) =
        fila.ok_or_else(|| "sin activar: no hay ningún recurso PostgreSQL en este servidor. Añade la conexión como recurso para monitorizar estos puntos.".to_string())?;
    let conexion = ConexionBd {
        tipo, nombre, host,
        puerto: puerto.and_then(|p| u16::try_from(p).ok()),
        usuario, contrasena: contrasena.clone(), base_datos, ruta,
    };
    conexion.validar()?;
    let mut cliente = conectar_postgresql(&conexion)
        .map_err(|e| limpiar_error(e, &contrasena))?;
    let fila = cliente.query_one(
        "SELECT \
         (SELECT count(*) FROM pg_stat_activity WHERE state='active' AND pid <> pg_backend_pid())::float8, \
         (SELECT count(*) FROM pg_stat_activity)::float8, \
         (SELECT setting::float8 FROM pg_settings WHERE name='max_connections'), \
         (SELECT count(*) FROM pg_stat_activity WHERE cardinality(pg_blocking_pids(pid)) > 0)::float8, \
         COALESCE((SELECT max(extract(epoch FROM now() - xact_start)) FROM pg_stat_activity WHERE state <> 'idle' AND xact_start IS NOT NULL), 0)::float8, \
         COALESCE((SELECT max(extract(epoch FROM now() - query_start)) FROM pg_stat_activity WHERE state='active' AND pid <> pg_backend_pid()), 0)::float8, \
         (SELECT CASE WHEN sum(blks_hit + blks_read) > 0 THEN 100.0 * sum(blks_hit) / sum(blks_hit + blks_read) ELSE 100 END FROM pg_stat_database)::float8, \
         (SELECT COALESCE(sum(deadlocks),0) FROM pg_stat_database)::float8, \
         (SELECT max(extract(epoch FROM replay_lag)) FROM pg_stat_replication)::float8, \
         (SELECT COALESCE(sum(pg_wal_lsn_diff(pg_current_wal_lsn(), restart_lsn)),0) FROM pg_replication_slots WHERE restart_lsn IS NOT NULL)::float8, \
         (SELECT COALESCE(sum(n_dead_tup),0) FROM pg_stat_user_tables)::float8",
        &[],
    ).map_err(|e| limpiar_error(error_postgres(&e), &contrasena))?;
    let v = |i: usize| fila.get::<_, Option<f64>>(i)
        .map(|x| json!((x * 10.0).round() / 10.0)).unwrap_or(Value::Null);
    let conexiones = v(1).as_f64().unwrap_or(0.0);
    let maximo = v(2).as_f64().unwrap_or(0.0);
    let uso = if maximo > 0.0 { (conexiones * 1000.0 / maximo).round() / 10.0 } else { 0.0 };
    // Tamaño total: consulta aparte y opcional (puede faltar permiso
    // sobre alguna base); si falla, el punto queda sin dato.
    let tamano = cliente.query_one(
        "SELECT COALESCE(sum(pg_database_size(datname)),0)::float8 \
         FROM pg_database WHERE datistemplate = false", &[])
        .ok().and_then(|f| f.get::<_, Option<f64>>(0))
        .map(|x| json!(x)).unwrap_or(Value::Null);
    Ok(json!({
        "conexiones_activas": v(0),
        "conexiones_totales": v(1),
        "uso_conexiones": uso,
        "sesiones_bloqueadas": v(3),
        "transaccion_mas_larga": v(4),
        "consulta_mas_larga": v(5),
        "cache_aciertos": v(6),
        "deadlocks": v(7),
        "lag_replicas": v(8),
        "wal_retenido": v(9),
        "tuplas_muertas": v(10),
        "tamano_bases": tamano,
    }))
}

/// Recurso guardado del tipo pedido (o el indicado por id).
fn recurso_guardado(bd: &rusqlite::Connection, recurso_id: Option<&str>,
                    tipo: &str, nombre_tipo: &str)
    -> Result<ConexionBd, String>
{
    use rusqlite::OptionalExtension;
    asegurar_tabla_recursos(bd)?;
    let fila = match recurso_id.filter(|r| !r.trim().is_empty()) {
        Some(id) => bd.query_row(
            "SELECT nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta \
             FROM recursos_bd WHERE id=?1 AND tipo=?2",
            rusqlite::params![id, tipo],
            |f| Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                    f.get::<_, String>(2)?, f.get::<_, Option<i64>>(3)?,
                    f.get::<_, String>(4)?, f.get::<_, String>(5)?,
                    f.get::<_, String>(6)?, f.get::<_, String>(7)?)),
        ).optional().map_err(|e| format!("no se pudo leer el recurso: {e}"))?,
        None => bd.query_row(
            "SELECT nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta \
             FROM recursos_bd WHERE tipo=?1 ORDER BY nombre, id LIMIT 1",
            rusqlite::params![tipo],
            |f| Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?,
                    f.get::<_, String>(2)?, f.get::<_, Option<i64>>(3)?,
                    f.get::<_, String>(4)?, f.get::<_, String>(5)?,
                    f.get::<_, String>(6)?, f.get::<_, String>(7)?)),
        ).optional().map_err(|e| format!("no se pudo leer el recurso: {e}"))?,
    };
    let (nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta) =
        fila.ok_or_else(|| format!(
            "sin activar: no hay ningún recurso {nombre_tipo} en este \
             servidor. Añade la conexión como recurso para monitorizar \
             estos puntos."))?;
    let conexion = ConexionBd {
        tipo, nombre, host,
        puerto: puerto.and_then(|p| u16::try_from(p).ok()),
        usuario, contrasena, base_datos, ruta,
    };
    conexion.validar()?;
    Ok(conexion)
}

/// Puntos de MySQL/MariaDB desde SHOW GLOBAL STATUS/VARIABLES.
fn puntos_mysql(conexion: &ConexionBd) -> Result<Value, String> {
    use mysql::prelude::Queryable;
    let mut conn = conectar_mysql(conexion)
        .map_err(|e| limpiar_error(e, &conexion.contrasena))?;
    let mut estado: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    let filas: Vec<(String, String)> = conn.query("SHOW GLOBAL STATUS")
        .map_err(|e| limpiar_error(format!("MySQL: {e}"), &conexion.contrasena))?;
    for (clave, valor) in filas {
        if let Ok(v) = valor.parse::<f64>() {
            estado.insert(clave, v);
        }
    }
    let mut variables: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    let filas: Vec<(String, String)> = conn.query(
        "SHOW GLOBAL VARIABLES WHERE Variable_name IN \
         ('max_connections','innodb_buffer_pool_size')")
        .unwrap_or_default();
    for (clave, valor) in filas {
        if let Ok(v) = valor.parse::<f64>() {
            variables.insert(clave, v);
        }
    }
    let de = |k: &str| estado.get(k).copied();
    let valor = |v: Option<f64>| v.map(|x| json!(x)).unwrap_or(Value::Null);
    let totales = de("Threads_connected").unwrap_or(0.0);
    let maximo = variables.get("max_connections").copied().unwrap_or(0.0);
    let paginas_datos = de("Innodb_buffer_pool_pages_data").unwrap_or(0.0);
    let paginas_total = de("Innodb_buffer_pool_pages_total").unwrap_or(0.0);
    Ok(json!({
        "conexiones_activas": valor(de("Threads_running")),
        "conexiones_totales": valor(de("Threads_connected")),
        "uso_conexiones": if maximo > 0.0 {
            json!((totales * 1000.0 / maximo).round() / 10.0)
        } else { Value::Null },
        "consultas_min": valor(de("Questions")),
        "consultas_lentas_min": valor(de("Slow_queries")),
        "esperas_bloqueo": valor(de("Innodb_row_lock_current_waits")),
        "uso_buffer_pool": if paginas_total > 0.0 {
            json!((paginas_datos * 1000.0 / paginas_total).round() / 10.0)
        } else { Value::Null },
        "conexiones_abortadas_min": valor(de("Aborted_connects")),
    }))
}

/// Puntos de SQL Server y su Agente (DMV y msdb).
async fn puntos_sqlserver_async(conexion: &ConexionBd, agente: bool)
    -> Result<Value, String>
{
    let mut cliente = conectar_sqlserver(conexion).await
        .map_err(|e| limpiar_error(e, &conexion.contrasena))?;
    if agente {
        let filas = consultar_sqlserver(&mut cliente,
            "SELECT \
             (SELECT COUNT(*) FROM msdb.dbo.sysjobhistory h \
              WHERE h.step_id = 0 AND h.run_status = 0 \
              AND msdb.dbo.agent_datetime(h.run_date, h.run_time) \
                  >= DATEADD(hour, -24, GETDATE())), \
             (SELECT COUNT(*) FROM msdb.dbo.sysjobactivity a \
              WHERE a.start_execution_date IS NOT NULL \
              AND a.stop_execution_date IS NULL \
              AND a.session_id = (SELECT MAX(session_id) \
                                  FROM msdb.dbo.syssessions)), \
             (SELECT COUNT(*) FROM msdb.dbo.sysjobs WHERE enabled = 1)",
            &[]).await
            .map_err(|e| limpiar_error(e, &conexion.contrasena))?;
        let fila = filas.first()
            .ok_or_else(|| "SQL Server no devolvió datos del Agente".to_string())?;
        let v = |i: usize| fila.get::<i32, _>(i)
            .map(|x| json!(x)).unwrap_or(Value::Null);
        return Ok(json!({
            "trabajos_fallidos_24h": v(0),
            "trabajos_en_ejecucion": v(1),
            "trabajos_habilitados": v(2),
        }));
    }
    let filas = consultar_sqlserver(&mut cliente,
        "SELECT \
         (SELECT COUNT(*) FROM sys.dm_exec_requests \
          WHERE session_id > 50 AND session_id <> @@SPID), \
         (SELECT COUNT(*) FROM sys.dm_exec_sessions \
          WHERE is_user_process = 1), \
         (SELECT COUNT(*) FROM sys.dm_os_waiting_tasks \
          WHERE blocking_session_id IS NOT NULL), \
         (SELECT TOP 1 cntr_value FROM sys.dm_os_performance_counters \
          WHERE counter_name = 'Buffer cache hit ratio'), \
         (SELECT TOP 1 cntr_value FROM sys.dm_os_performance_counters \
          WHERE counter_name = 'Buffer cache hit ratio base'), \
         (SELECT TOP 1 cntr_value FROM sys.dm_os_performance_counters \
          WHERE counter_name = 'Page life expectancy'), \
         (SELECT physical_memory_in_use_kb / 1024.0 \
          FROM sys.dm_os_process_memory)",
        &[]).await
        .map_err(|e| limpiar_error(e, &conexion.contrasena))?;
    let fila = filas.first()
        .ok_or_else(|| "SQL Server no devolvió datos".to_string())?;
    let entero = |i: usize| fila.get::<i32, _>(i).map(|x| x as f64);
    let largo = |i: usize| fila.get::<i64, _>(i).map(|x| x as f64)
        .or_else(|| entero(i));
    let valor = |v: Option<f64>| v.map(|x| json!(x)).unwrap_or(Value::Null);
    let (aciertos, base) = (largo(3).unwrap_or(0.0), largo(4).unwrap_or(0.0));
    Ok(json!({
        "sesiones_activas": valor(entero(0)),
        "sesiones_totales": valor(entero(1)),
        "sesiones_bloqueadas": valor(entero(2)),
        "cache_aciertos": if base > 0.0 {
            json!((aciertos * 1000.0 / base).round() / 10.0)
        } else { Value::Null },
        "esperanza_vida_pagina": valor(largo(5)),
        "memoria_usada": valor(fila.get::<f64, _>(6)
            .map(|mb| mb * 1_048_576.0)),
    }))
}

/// Puntos por consultas de MySQL, MariaDB, SQL Server y su Agente,
/// reutilizando el recurso de base de datos guardado en el agente.
pub fn puntos_bd(bd: &rusqlite::Connection, recurso_id: Option<&str>,
                 aplicacion_id: &str) -> Result<Value, String>
{
    match aplicacion_id {
        "mysql" | "mariadb" => {
            let conexion = recurso_guardado(bd, recurso_id, "mysql",
                                            "MySQL/MariaDB")?;
            puntos_mysql(&conexion)
        }
        "sqlserver" | "sqlserver-agent" => {
            let conexion = recurso_guardado(bd, recurso_id, "sqlserver",
                                            "SQL Server")?;
            let agente = aplicacion_id == "sqlserver-agent";
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all().build()
                .map_err(|e| format!("no se pudo preparar la conexión: {e}"))?;
            runtime.block_on(puntos_sqlserver_async(&conexion, agente))
        }
        _ => Err("sin activar: este punto aún no se recoge en el agente".into()),
    }
}
