use std::{env, fs, io, path::PathBuf};

include!("src/app_icon_render.rs");

fn resource(res: &mut Vec<u8>, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize with two ordinal identifiers
    for word in [0xffff, kind, 0xffff, id] {
        res.extend_from_slice(&word.to_le_bytes());
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&language.to_le_bytes());
    res.extend_from_slice(&[0; 8]); // Version and Characteristics
    res.extend_from_slice(data);
    res.resize(res.len().next_multiple_of(4), 0);
}

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/app_icon_render.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return Ok(());
    }

    let mut res = Vec::new();
    resource(&mut res, 0, 0, 0, 0, &[]);
    let mut group = vec![0, 0, 1, 0];
    group.extend_from_slice(&(APP_ICON_SIZES.len() as u16).to_le_bytes());
    let mut ico = vec![0, 0, 1, 0];
    ico.extend_from_slice(&(APP_ICON_SIZES.len() as u16).to_le_bytes());
    let mut ico_data = Vec::new();
    let mut ico_offset = 6u32 + (APP_ICON_SIZES.len() as u32) * 16;
    for (index, &size) in APP_ICON_SIZES.iter().enumerate() {
        let id = (index + 1) as u16;
        let dib = encode_ico_dib(size);
        resource(&mut res, 3, id, 0x1030, 0x0409, &dib); // RT_ICON
        let prefix = icon_entry_prefix(size, dib.len());
        group.extend_from_slice(&prefix);
        group.extend_from_slice(&id.to_le_bytes());
        ico.extend_from_slice(&prefix);
        ico.extend_from_slice(&ico_offset.to_le_bytes());
        ico_offset += dib.len() as u32;
        ico_data.extend_from_slice(&dib);
    }
    ico.extend_from_slice(&ico_data);
    resource(&mut res, 14, 1, 0x1030, 0x0409, &group); // RT_GROUP_ICON

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let res_path = out_dir.join("typeriary_icon.res");
    fs::write(&res_path, res)?;
    fs::write(out_dir.join("typeriary.ico"), ico)?;
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
    Ok(())
}
