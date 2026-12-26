//! Benchmark-only fixture helper: seed a throw-away Rustbird profile directly
//! through the store library in the requested storage format. Not part of the
//! Rustbird application or its release binary.

use rustbird_store::{EncryptionMode, StorageFormat, Store};
use std::path::PathBuf;

fn parse_format(text: &str) -> Result<StorageFormat, String> {
    match text.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "sqlite" | "sql" => Ok(StorageFormat::Sqlite),
        "mbox" | "thunderbird" | "thunderbird-mbox" => Ok(StorageFormat::Mbox),
        "parquet" => Ok(StorageFormat::Parquet),
        "parquet-zeroduck"
        | "parquet+zeroduck"
        | "zeroduck"
        | "zeroduck-parquet"
        | "parquet-duckdb"
        | "parquet+duckdb"
        | "duckdb"
        | "duckdb-parquet" => Ok(StorageFormat::ParquetZeroDuck),
        "folder" | "maildir" | "eml" => Ok(StorageFormat::Folder),
        "cas" => Ok(StorageFormat::Cas),
        other => Err(format!("unknown storage format '{}'", other)),
    }
}

fn parse_encryption(text: &str) -> Result<EncryptionMode, String> {
    match text.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "none" | "plain" => Ok(EncryptionMode::None),
        "aes128" | "aes-128" | "aes128gcm" | "aes-128-gcm" => Ok(EncryptionMode::Aes128Gcm),
        "aes256" | "aes-256" | "aes256gcm" | "aes-256-gcm" => Ok(EncryptionMode::Aes256Gcm),
        other => Err(format!("unknown encryption mode '{}'", other)),
    }
}

fn fail(message: &str) -> ! {
    eprintln!("bench_seed: {}", message);
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        fail("usage: bench_seed PROFILE STORAGE_FORMAT ENCRYPTION FOLDER=MBOX [...]");
    }
    let profile = PathBuf::from(&args[1]);
    let format = parse_format(&args[2]).unwrap_or_else(|e| fail(&e));
    let encryption = parse_encryption(&args[3]).unwrap_or_else(|e| fail(&e));
    let store = Store::new(profile.join("Mail"));
    store.set_encryption_mode(encryption);
    store.set_storage_format(format);
    for spec in &args[4..] {
        let Some((folder, path)) = spec.split_once('=') else {
            fail(&format!("expected FOLDER=MBOX, got '{}'", spec));
        };
        let data =
            std::fs::read(path).unwrap_or_else(|e| fail(&format!("cannot read '{}': {}", path, e)));
        if !store.folder_exists(folder) {
            store
                .create_folder(folder)
                .unwrap_or_else(|e| fail(&format!("create '{}': {}", folder, e)));
        }
        let count = store
            .import_mbox(folder, &data)
            .unwrap_or_else(|e| fail(&format!("import '{}': {}", path, e)));
        println!("seeded {} message(s) into {}", count, folder);
    }
}
