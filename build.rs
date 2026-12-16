fn main() {
    #[cfg(windows)]
    {
        use embed_manifest::{embed_manifest, new_manifest};
        // Al hacer doble clic, Windows pide permisos de administrador.
        let manifest = new_manifest("Farant.Agent")
            .requested_execution_level(embed_manifest::manifest::ExecutionLevel::RequireAdministrator);
        embed_manifest(manifest).expect("no se pudo incrustar el manifiesto");
    }
}
