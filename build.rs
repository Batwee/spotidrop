//! Script de build : intègre l'icône de l'application dans l'exécutable Windows.
//!
//! Sur les autres plateformes, il ne fait rien : l'icône de fenêtre est gérée
//! à l'exécution par [`eframe`].

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.png");

    #[cfg(windows)]
    {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("FileDescription", "SpotiDrop — Exportify CSV vers audio");
        resource.set("ProductName", "SpotiDrop");
        resource.set("LegalCopyright", "GPL-3.0-or-later");
        if let Err(error) = resource.compile() {
            // Ne bloque pas la compilation : l'exe reste fonctionnel sans icône.
            eprintln!("cargo:warning=icône non intégrée : {error}");
        }
    }
}
