fn main() {
    println!("cargo:rerun-if-changed=resources/proxyenv.rc");
    println!("cargo:rerun-if-changed=assets/ProxyEnv.ico");
    println!("cargo:rerun-if-changed=assets/ProxyEnv.TrayOn.ico");
    println!("cargo:rerun-if-changed=assets/ProxyEnv.TrayOff.ico");
    embed_resource::compile_for_everything("resources/proxyenv.rc", embed_resource::NONE);
}
