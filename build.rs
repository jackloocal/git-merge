fn main() {
    println!("cargo:rerun-if-changed=src/schema.sql");
    slint_build::compile("ui/app.slint").expect("slint build");
}
