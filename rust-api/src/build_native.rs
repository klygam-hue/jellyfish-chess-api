use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const REVISION: u32 = 4;

fn compiler(root: &Path) -> Option<(PathBuf, bool)> {
    let zig = root.join(format!(
        "tools/cpp-toolchain/ziglang/zig{}",
        env::consts::EXE_SUFFIX
    ));
    if cfg!(windows) && zig.is_file() {
        return Some((zig, true));
    }
    if let Some(paths) = env::var_os("PATH") {
        for name in ["g++", "clang++", "zig"] {
            if let Some(candidate) = env::split_paths(&paths)
                .map(|path| path.join(format!("{name}{}", env::consts::EXE_SUFFIX)))
                .find(|path| path.is_file())
            {
                return Some((candidate, name == "zig"));
            }
        }
    }
    zig.is_file().then_some((zig, true))
}

fn hash(path: &Path) -> std::io::Result<String> {
    Ok(format!("{:x}", Sha256::digest(fs::read(path)?)))
}

pub fn run(root: &Path, tune_native: bool) -> Result<(), Box<dyn std::error::Error>> {
    let root = std::path::absolute(root)?;
    let native = root.join("native");
    let output = native.join("build");
    let source = native.join("jellyfish.cpp");
    let mut digest = Sha256::new();
    digest.update(fs::read(&source)?);
    digest.update(fs::read(native.join("vendor/chess.hpp"))?);
    let source_hash = format!("{:x}", digest.finalize());
    let filename = format!(
        "{}jellyfish_native_{}_r{REVISION}{}{}",
        env::consts::DLL_PREFIX,
        &source_hash[..12],
        if tune_native { "_host" } else { "" },
        env::consts::DLL_SUFFIX
    );
    let target = output.join(&filename);
    let manifest = output.join("build.json");
    if let Ok(bytes) = fs::read(&manifest)
        && let Ok(previous) = serde_json::from_slice::<Value>(&bytes)
        && previous["abi"] == 1
        && previous["build_revision"] == REVISION
        && previous["sources_sha256"] == source_hash
        && previous["binary"] == filename
        && let Ok(checksum) = hash(&target)
        && previous["binary_sha256"] == checksum
    {
        println!("Already built: {}", target.display());
        return Ok(());
    }
    fs::create_dir_all(&output)?;
    let (binary, zig) = compiler(&root).ok_or("Install GCC, Clang or Zig with C++17 support")?;
    let mut command = Command::new(&binary);
    let mut compiler_args = Vec::new();
    if zig {
        compiler_args.push("c++");
    }
    let mut flags = vec!["-std=c++17", "-O3", "-DNDEBUG", "-shared"];
    if !cfg!(windows) {
        flags.extend(["-fPIC", "-pthread"]);
    } else if zig {
        flags.extend(["-target", "x86_64-windows-gnu", "-lucrtbase"]);
    }
    if tune_native {
        flags.push(if cfg!(target_arch = "aarch64") {
            "-mcpu=native"
        } else {
            "-march=native"
        });
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::is_x86_feature_detected!("bmi2") {
            flags.push("-DCHESS_USE_PEXT");
        }
    }
    let temp_binary = output.join(format!("tmp-{}{}", Uuid::new_v4(), env::consts::DLL_SUFFIX));
    let status = command
        .args(&compiler_args)
        .args(&flags)
        .arg(&source)
        .arg("-o")
        .arg(&temp_binary)
        .current_dir(&root)
        .env("ZIG_GLOBAL_CACHE_DIR", root.join("data/cache/zig"))
        .status()?;
    let installed = (|| -> Result<String, Box<dyn std::error::Error>> {
        if !status.success() {
            return Err(format!("C++ compile exited with {status}").into());
        }
        let checksum = hash(&temp_binary)?;
        fs::rename(&temp_binary, &target)?;
        Ok(checksum)
    })();
    let _ = fs::remove_file(&temp_binary);
    let checksum = installed?;
    let mut compiler_record = vec![binary.to_string_lossy().into_owned()];
    compiler_record.extend(compiler_args.into_iter().map(str::to_owned));
    let temporary = output.join(format!("build-{}.json", Uuid::new_v4()));
    let record = json!({
        "abi": 1, "build_revision": REVISION, "compiler": compiler_record, "flags": flags,
        "binary": filename, "sources_sha256": source_hash, "binary_sha256": checksum
    });
    fs::write(&temporary, serde_json::to_vec_pretty(&record)?)?;
    let result = fs::rename(&temporary, &manifest);
    let _ = fs::remove_file(&temporary);
    result?;
    println!("Built: {}", target.display());
    Ok(())
}
