// Monitorización de procesos PM2: el agente pregunta a PM2 con
// `pm2 jlist` (argumentos fijos, sin shell) qué procesos hay y en
// qué estado. La selección de cuáles vigilar vive en la
// configuración de la aplicación PM2 monitorizada
// (configuracion.procesos_pm2, lista de nombres; sin lista =
// todos). En cada ciclo viaja el estado de los seleccionados y el
// centro abre la alerta si uno deja de estar online; la
// notificación espera 5 minutos, como una caída de servidor, para
// no hacer spam con reinicios.
//
// Ojo: PM2 es por usuario (cada uno tiene su demonio y su
// PM2_HOME). El agente ve los procesos del usuario con el que
// corre; si PM2 corre con otro usuario, aquí no aparecerán.

use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ProcesoPm2 {
    pub nombre: String,
    /// Estado de PM2: online, stopped, errored, launching…
    /// En cluster, resumen: online si todas las instancias lo
    /// están; si no, el estado de las que no lo están.
    pub estado_pm2: String,
    pub instancias: usize,
    pub en_linea: usize,
    pub reinicios: u64,
    pub cpu: f64,
    pub memoria_mb: f64,
}

impl ProcesoPm2 {
    pub fn corriendo(&self) -> bool {
        self.instancias > 0 && self.en_linea == self.instancias
    }
}

/// Parsea la salida de `pm2 jlist` (un array JSON; a veces PM2
/// escribe avisos antes, así que se busca el primer '[').
/// Las instancias cluster con el mismo nombre se agrupan.
pub fn parsear_jlist(salida: &str) -> Vec<ProcesoPm2> {
    let valor = salida.match_indices('[')
        .find_map(|(inicio, _)| {
            serde_json::from_str::<serde_json::Value>(&salida[inicio..]).ok()
        });
    let Some(valor) = valor else { return Vec::new() };
    let Some(lista) = valor.as_array() else { return Vec::new() };
    let mut grupos: BTreeMap<String, ProcesoPm2> = BTreeMap::new();
    for p in lista {
        let nombre = p.get("name").and_then(|n| n.as_str())
            .unwrap_or("").trim().to_string();
        if nombre.is_empty() { continue; }
        let env = p.get("pm2_env");
        let estado = env.and_then(|e| e.get("status"))
            .and_then(|s| s.as_str()).unwrap_or("").to_string();
        let reinicios = env.and_then(|e| e.get("restart_time"))
            .and_then(|r| r.as_u64()).unwrap_or(0);
        let monit = p.get("monit");
        let cpu = monit.and_then(|m| m.get("cpu"))
            .and_then(|c| c.as_f64()).unwrap_or(0.0);
        let memoria_mb = monit.and_then(|m| m.get("memory"))
            .and_then(|m| m.as_f64()).unwrap_or(0.0) / 1_048_576.0;
        let grupo = grupos.entry(nombre.clone()).or_insert(ProcesoPm2 {
            nombre, estado_pm2: String::new(), instancias: 0,
            en_linea: 0, reinicios: 0, cpu: 0.0, memoria_mb: 0.0,
        });
        grupo.instancias += 1;
        if estado.eq_ignore_ascii_case("online") {
            grupo.en_linea += 1;
        } else if grupo.estado_pm2.is_empty()
            || grupo.estado_pm2.eq_ignore_ascii_case("online") {
            grupo.estado_pm2 = estado.clone();
        }
        grupo.reinicios = grupo.reinicios.max(reinicios);
        grupo.cpu += cpu;
        grupo.memoria_mb += memoria_mb;
    }
    let mut salida: Vec<ProcesoPm2> = grupos.into_values().collect();
    for g in &mut salida {
        if g.corriendo() { g.estado_pm2 = "online".to_string(); }
        else if g.estado_pm2.is_empty() { g.estado_pm2 = "desconocido".to_string(); }
    }
    salida.sort_by(|a, b| a.nombre.to_lowercase().cmp(&b.nombre.to_lowercase()));
    salida
}

/// Procesos del PM2 local. Error claro si el comando no está o
/// PM2 no responde.
pub fn listar() -> Result<Vec<ProcesoPm2>, String> {
    let mut comando = std::process::Command::new("pm2");
    comando.arg("jlist");
    // Timeout duro de 8 s: un pm2 colgado no puede congelar el
    // ciclo de 10 s.
    let (ok, salida, errores) =
        crate::ejecutar_con_limite_completo(comando, 8, 8 * 1024 * 1024)
            .map_err(|e| if e.contains("os error 2") {
                "PM2 no está instalado en este servidor (no se encuentra el comando pm2).".to_string()
            } else {
                format!("PM2 no responde: {e}")
            })?;
    if !ok {
        let detalle = String::from_utf8_lossy(&errores);
        let primera = detalle.lines().next().unwrap_or("").trim();
        return Err(if primera.is_empty() {
            "PM2 no responde.".to_string()
        } else {
            format!("PM2 no responde: {primera}")
        });
    }
    Ok(parsear_jlist(&String::from_utf8_lossy(&salida)))
}

/// Nombres seleccionados en la configuración de la aplicación
/// PM2. None = sin selección guardada: se vigilan todos.
pub fn seleccionados(configuracion: &serde_json::Value) -> Option<Vec<String>> {
    configuracion.get("procesos_pm2")?.as_array().map(|lista| {
        lista.iter().filter_map(|v| v.as_str())
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect()
    })
}

pub fn es_pm2(configuracion: &serde_json::Value) -> bool {
    configuracion.get("aplicacion_id").and_then(|v| v.as_str()) == Some("pm2")
}

/// Estado para el centro en cada ciclo, o None si PM2 no está
/// monitorizado. Si PM2 no responde se manda disponible false y
/// el centro no abre alertas de proceso (la propia aplicación
/// PM2 ya alertará de su caída).
pub fn estado_para_centro(
    aplicaciones: &[crate::AplicacionMonitorizada],
) -> Option<serde_json::Value> {
    let pm2s: Vec<&crate::AplicacionMonitorizada> = aplicaciones.iter()
        .filter(|a| es_pm2(&a.configuracion)).collect();
    if pm2s.is_empty() {
        // Con aplicaciones monitorizadas pero sin PM2, se manda
        // la lista vacía para que el centro limpie alertas de
        // procesos que ya no se vigilan.
        return if aplicaciones.is_empty() { None } else {
            Some(serde_json::json!({"disponible": true, "procesos": []}))
        };
    }
    let procesos = match listar() {
        Ok(lista) => lista,
        Err(error) => return Some(serde_json::json!({
            "disponible": false, "error": error, "procesos": []})),
    };
    let mut salida = Vec::new();
    for app in pm2s {
        let nombres: Vec<String> = match seleccionados(&app.configuracion) {
            Some(sel) => sel,
            None => procesos.iter().map(|p| p.nombre.clone()).collect(),
        };
        for nombre in nombres {
            match procesos.iter().find(|p| p.nombre == nombre) {
                Some(p) => salida.push(serde_json::json!({
                    "aplicacion_id": app.id,
                    "nombre": p.nombre,
                    "estado": if p.corriendo() { "activo" } else { "detenido" },
                    "estado_pm2": p.estado_pm2,
                    "instancias": p.instancias,
                    "en_linea": p.en_linea,
                    "reinicios": p.reinicios,
                    "existe": true,
                })),
                None => salida.push(serde_json::json!({
                    "aplicacion_id": app.id,
                    "nombre": nombre,
                    "estado": "detenido",
                    "estado_pm2": "no existe",
                    "instancias": 0,
                    "en_linea": 0,
                    "reinicios": 0,
                    "existe": false,
                })),
            }
        }
    }
    Some(serde_json::json!({"disponible": true, "procesos": salida}))
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn parsea_jlist_agrupa_cluster_y_ordena() {
        let salida = concat!(
            "[PM2] aviso previo\n",
            "[{\"name\":\"web\",\"pid\":10,\"pm2_env\":{\"status\":\"online\",\"restart_time\":2},\"monit\":{\"cpu\":1.5,\"memory\":52428800}},",
            "{\"name\":\"web\",\"pid\":11,\"pm2_env\":{\"status\":\"online\",\"restart_time\":3},\"monit\":{\"cpu\":0.5,\"memory\":52428800}},",
            "{\"name\":\"api\",\"pid\":0,\"pm2_env\":{\"status\":\"errored\",\"restart_time\":9},\"monit\":{\"cpu\":0,\"memory\":0}},",
            "{\"name\":\"\",\"pm2_env\":{\"status\":\"online\"}}]",
        );
        let lista = parsear_jlist(salida);
        assert_eq!(lista.len(), 2);
        assert_eq!(lista[0].nombre, "api");
        assert!(!lista[0].corriendo());
        assert_eq!(lista[0].estado_pm2, "errored");
        assert_eq!(lista[1].nombre, "web");
        assert!(lista[1].corriendo());
        assert_eq!(lista[1].instancias, 2);
        assert_eq!(lista[1].en_linea, 2);
        assert_eq!(lista[1].reinicios, 3);
        assert_eq!(lista[1].memoria_mb, 100.0);
    }

    #[test]
    fn cluster_con_una_instancia_caida_no_corre() {
        let salida = concat!(
            "[{\"name\":\"web\",\"pm2_env\":{\"status\":\"online\"}},",
            "{\"name\":\"web\",\"pm2_env\":{\"status\":\"stopped\"}}]",
        );
        let lista = parsear_jlist(salida);
        assert_eq!(lista.len(), 1);
        assert!(!lista[0].corriendo());
        assert_eq!(lista[0].estado_pm2, "stopped");
        assert_eq!(lista[0].en_linea, 1);
    }

    #[test]
    fn seleccion_desde_configuracion() {
        let cfg = serde_json::json!({"aplicacion_id": "pm2",
            "procesos_pm2": ["web", " api ", ""]});
        assert!(es_pm2(&cfg));
        assert_eq!(seleccionados(&cfg),
                   Some(vec!["web".to_string(), "api".to_string()]));
        let sin = serde_json::json!({"aplicacion_id": "pm2"});
        assert_eq!(seleccionados(&sin), None);
        assert!(!es_pm2(&serde_json::json!({"aplicacion_id": "docker"})));
    }
}
