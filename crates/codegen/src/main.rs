use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;

const PACKAGE: &str = "zaporteiro.v1";
const PROTO_FILES: [&str; 4] = [
    "zaporteiro/v1/command.proto",
    "zaporteiro/v1/delivery.proto",
    "zaporteiro/v1/direct_session.proto",
    "zaporteiro/v1/event.proto",
];
const HEADER: &str = "#![allow(clippy::all)]\n";

fn main() -> ExitCode {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if let Err(err) = generate(&root) {
        eprintln!("codegen: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn generate(root: &Path) -> io::Result<()> {
    let proto = root.join("proto").canonicalize()?;
    let out = root.join("src/generated");
    let descriptors = out.join("descriptors.bin");
    let messages = out.join(format!("{PACKAGE}.rs"));
    let serde = out.join(format!("{PACKAGE}.serde.rs"));

    if out.exists() {
        fs::remove_dir_all(&out)?;
    }
    fs::create_dir_all(&out)?;

    let files = PROTO_FILES.map(|file| proto.join(file));
    prost_build::Config::new()
        .out_dir(&out)
        .compile_well_known_types()
        .extern_path(".google.protobuf", "::pbjson_types")
        .file_descriptor_set_path(&descriptors)
        .compile_protos(&files, &[proto])?;

    pbjson_build::Builder::new()
        .out_dir(&out)
        .register_descriptors(&fs::read(&descriptors)?)?
        .build(&[format!(".{PACKAGE}")])?;

    let generated = format!(
        "{HEADER}{}{}",
        fs::read_to_string(&messages)?,
        fs::read_to_string(&serde)?
    );
    fs::write(&messages, generated)?;
    fs::remove_file(&serde)?;
    fs::remove_file(&descriptors)
}
