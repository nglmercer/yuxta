use std::path::Path;
use std::process::Command;

fn main() {
    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
    let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    println!("cargo::rerun-if-changed={}", web.join("src").display());
    println!("cargo::rerun-if-changed={}", web.join("tsconfig.json").display());
    let local = web.join("node_modules/.bin/tsc");
    let tsc = if local.exists() { local.into_os_string() } else { "tsc".into() };
    let status = Command::new(&tsc).arg("-p").arg(&web).arg("--outDir").arg(&out).status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("compiling the web client failed ({s})"),
        Err(e) => panic!("the web client needs the TypeScript compiler: run `npm install` in web/ or install typescript ({e})"),
    }
}
