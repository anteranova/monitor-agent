// Monitorización de contenedores Docker: el agente pregunta al
// demonio local con el CLI de Docker (argumentos fijos, sin shell)
// qué contenedores hay y en qué estado. La selección de cuáles
// vigilar vive en la configuración de la aplicación Docker
// monitorizada (configuracion.contenedores, lista de nombres; sin
// lista = todos). En cada ciclo viaja el estado de los
// seleccionados y el centro abre la alerta si uno deja de correr;
// la notificación espera 5 minutos, como una caída de servidor,
// para no hacer spam con reinicios.

use serde::Serialize;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Contenedor {
    pub nombre: String,
    pub imagen: String,
    /// Estado de Docker: running, exited, paused, restarting…
    pub estado_docker: String,
    pub status: String,
}

impl Contenedor {
    pub fn corriendo(&self) -> bool {
        self.estado_docker.eq_ignore_ascii_case("running")
    }
}

/// Parsea la salida de `docker ps -a --format {{json .}}`
/// (un JSON por línea).
pub fn parsear_ps(salida: &str) -> Vec<Contenedor> {
    let mut lista: Vec<Contenedor> = salida.lines()
        .filter_map(|linea| serde_json::from_str::<serde_json::Value>(linea.trim()).ok())
        .filter_map(|v| {
            let nombres = v.get("Names").and_then(|n| n.as_str()).unwrap_or("");
            let nombre = nombres.split(',').next().unwrap_or("")
                .trim().trim_start_matches('/').to_string();
            if nombre.is_empty() { return None; }
            Some(Contenedor {
                nombre,
                imagen: v.get("Image").and_then(|n| n.as_str())
                    .unwrap_or("").to_string(),
                estado_docker: v.get("State").and_then(|n| n.as_str())
                    .unwrap_or("").to_string(),
                status: v.get("Status").and_then(|n| n.as_str())
                    .unwrap_or("").to_string(),
            })
        })
        .collect();
    lista.sort_by(|a, b| a.nombre.to_lowercase().cmp(&b.nombre.to_lowercase()));
    lista.dedup_by(|a, b| a.nombre == b.nombre);
    lista
}

/// Contenedores del demonio local. Error claro si el CLI no está
/// o el demonio no responde (Docker parado, sin permisos…).
pub fn listar() -> Result<Vec<Contenedor>, String> {
    let mut comando = std::process::Command::new("docker");
    comando.args(["ps", "-a", "--no-trunc", "--format", "{{json .}}"]);
    // Timeout duro de 8 s: un docker colgado (demonio que no
    // contesta) no puede congelar el ciclo de 10 s.
    let (ok, salida, errores) =
        crate::ejecutar_con_limite_completo(comando, 8, 8 * 1024 * 1024)
            .map_err(|e| if e.contains("os error 2") {
                "Docker no está instalado en este servidor (no se encuentra el comando docker).".to_string()
            } else {
                format!("Docker no responde: {e}")
            })?;
    if !ok {
        let detalle = String::from_utf8_lossy(&errores);
        let primera = detalle.lines().next().unwrap_or("").trim();
        return Err(if primera.is_empty() {
            "Docker no responde. ¿Está el demonio en marcha?".to_string()
        } else {
            format!("Docker no responde: {primera}")
        });
    }
    Ok(parsear_ps(&String::from_utf8_lossy(&salida)))
}

/// Nombres seleccionados en la configuración de la aplicación
/// Docker. None = sin selección guardada: se vigilan todos.
pub fn seleccionados(configuracion: &serde_json::Value) -> Option<Vec<String>> {
    configuracion.get("contenedores")?.as_array().map(|lista| {
        lista.iter().filter_map(|v| v.as_str())
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect()
    })
}

pub fn es_docker(configuracion: &serde_json::Value) -> bool {
    configuracion.get("aplicacion_id").and_then(|v| v.as_str()) == Some("docker")
}

/// Estado para el centro en cada ciclo, o None si Docker no está
/// monitorizado. Si el demonio no responde se manda disponible
/// false y el centro no abre alertas de contenedor (la propia
/// aplicación Docker ya alertará de su caída).
pub fn estado_para_centro(
    aplicaciones: &[crate::AplicacionMonitorizada],
) -> Option<serde_json::Value> {
    let dockers: Vec<&crate::AplicacionMonitorizada> = aplicaciones.iter()
        .filter(|a| es_docker(&a.configuracion)).collect();
    if dockers.is_empty() {
        // Con aplicaciones monitorizadas pero sin Docker, se manda
        // la lista vacía para que el centro limpie alertas de
        // contenedores que ya no se vigilan.
        return if aplicaciones.is_empty() { None } else {
            Some(serde_json::json!({"disponible": true, "contenedores": []}))
        };
    }
    let contenedores = match listar() {
        Ok(lista) => lista,
        Err(error) => return Some(serde_json::json!({
            "disponible": false, "error": error, "contenedores": []})),
    };
    let mut salida = Vec::new();
    for app in dockers {
        let nombres: Vec<String> = match seleccionados(&app.configuracion) {
            Some(sel) => sel,
            None => contenedores.iter().map(|c| c.nombre.clone()).collect(),
        };
        for nombre in nombres {
            match contenedores.iter().find(|c| c.nombre == nombre) {
                Some(c) => salida.push(serde_json::json!({
                    "aplicacion_id": app.id,
                    "nombre": c.nombre,
                    "imagen": c.imagen,
                    "estado": if c.corriendo() { "activo" } else { "detenido" },
                    "estado_docker": c.estado_docker,
                    "status": c.status,
                    "existe": true,
                })),
                None => salida.push(serde_json::json!({
                    "aplicacion_id": app.id,
                    "nombre": nombre,
                    "imagen": "",
                    "estado": "detenido",
                    "estado_docker": "no existe",
                    "status": "",
                    "existe": false,
                })),
            }
        }
    }
    Some(serde_json::json!({"disponible": true, "contenedores": salida}))
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn parsea_ps_y_ordena() {
        let salida = concat!(
            "{\"Names\":\"web\",\"Image\":\"nginx:1.27\",\"State\":\"running\",\"Status\":\"Up 2 hours\"}\n",
            "{\"Names\":\"/api,api-alias\",\"Image\":\"mi-api:latest\",\"State\":\"exited\",\"Status\":\"Exited (1) 5 minutes ago\"}\n",
            "no es json\n",
            "{\"Names\":\"\",\"Image\":\"x\",\"State\":\"running\",\"Status\":\"Up\"}\n",
        );
        let lista = parsear_ps(salida);
        assert_eq!(lista.len(), 2);
        assert_eq!(lista[0].nombre, "api");
        assert!(!lista[0].corriendo());
        assert_eq!(lista[1].nombre, "web");
        assert!(lista[1].corriendo());
    }

    #[test]
    fn seleccion_desde_configuracion() {
        let cfg = serde_json::json!({"aplicacion_id": "docker",
            "contenedores": ["web", " api ", ""]});
        assert!(es_docker(&cfg));
        assert_eq!(seleccionados(&cfg),
                   Some(vec!["web".to_string(), "api".to_string()]));
        let sin = serde_json::json!({"aplicacion_id": "docker"});
        assert_eq!(seleccionados(&sin), None);
        assert!(!es_docker(&serde_json::json!({"aplicacion_id": "nginx"})));
    }
}
