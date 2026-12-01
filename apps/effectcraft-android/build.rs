fn main() {
    println!("cargo:rerun-if-env-changed=EC_RELAY_TOKEN");
    println!("cargo:rerun-if-env-changed=EC_RELAY_REPO");
}
