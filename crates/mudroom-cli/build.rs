fn main() {
    println!("cargo:rerun-if-env-changed=MUDROOM_RELEASE_VERSION");
}
