use std::{io::Read, path::Path};

const X86_64: u32 = 0x0100_0007;
const ARM64: u32 = 0x0100_000C;

pub(super) fn verify(bytes: &[u8], architecture: &str) -> Result<(), String> {
    let cpu = match architecture {
        "x86_64" => X86_64,
        "aarch64" => ARM64,
        _ => return Err("Arsitektur pembaruan macOS tidak didukung.".into()),
    };
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let entries = archive
        .entries()
        .map_err(|e| format!("Paket macOS tidak valid: {e}"))?;
    let expected = Path::new("WhisperTube.app/Contents/MacOS/whispertube");
    let mut found = false;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Entry paket macOS tidak valid: {e}"))?;
        if entry
            .path()
            .map_err(|e| format!("Path paket macOS tidak valid: {e}"))?
            != expected
        {
            continue;
        }
        if found || !entry.header().entry_type().is_file() {
            return Err("Executable pembaruan macOS harus berupa satu file biasa.".into());
        }
        if !supports_cpu(&mut entry, cpu)
            .map_err(|e| format!("Header executable macOS tidak valid: {e}"))?
        {
            return Err(
                "Arsitektur executable pembaruan tidak cocok dengan aplikasi macOS ini.".into(),
            );
        }
        found = true;
    }
    if !found {
        return Err("Executable WhisperTube tidak ditemukan dalam paket macOS.".into());
    }
    Ok(())
}

fn supports_cpu(input: &mut impl Read, cpu: u32) -> std::io::Result<bool> {
    let mut header = [0; 8];
    input.read_exact(&mut header)?;
    let magic = u32::from_be_bytes(header[..4].try_into().unwrap());
    let field = header[4..].try_into().unwrap();
    if magic == 0xCFFA_EDFE {
        return Ok(u32::from_le_bytes(field) == cpu);
    }
    if magic == 0xFEED_FACF {
        return Ok(u32::from_be_bytes(field) == cpu);
    }
    let entry_size = match magic {
        0xCAFE_BABE => 20,
        0xCAFE_BABF => 32,
        _ => return Ok(false),
    };
    let slices = u32::from_be_bytes(field);
    if !(1..=32).contains(&slices) {
        return Ok(false);
    }
    let mut matches = false;
    for _ in 0..slices {
        let mut entry = [0; 32];
        input.read_exact(&mut entry[..entry_size])?;
        matches |= u32::from_be_bytes(entry[..4].try_into().unwrap()) == cpu;
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_signed_package_candidate_for_a_different_cpu_before_install() {
        use flate2::{write::GzEncoder, Compression};
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_gnu();
        let mut executable = [0; 32];
        executable[..4].copy_from_slice(&0xCFFA_EDFE_u32.to_be_bytes());
        executable[4..8].copy_from_slice(&ARM64.to_le_bytes());
        header.set_size(executable.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(
                &mut header,
                "WhisperTube.app/Contents/MacOS/whispertube",
                &executable[..],
            )
            .unwrap();
        let bytes = archive.into_inner().unwrap().finish().unwrap();
        assert!(verify(&bytes, "aarch64").is_ok());
        assert!(verify(&bytes, "x86_64").unwrap_err().contains("Arsitektur"));
    }
}
