use embed_manifest::{embed_manifest, new_manifest};
use std::path::PathBuf;
use std::time::SystemTime;

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_MANIFEST: u32 = 24;
const LANG_EN_US: u32 = 0x0409;

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let icon_bytes = std::fs::read("assets/icon.ico").expect("read assets/icon.ico");
        let (icons, group_icon) = parse_ico(&icon_bytes);
        let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        std::fs::create_dir_all(&out_dir).expect("create OUT_DIR");

        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // 默认清单：asInvoker（不提权）+ PerMonitorV2 DPI + UTF-8 + 长路径
            embed_manifest(new_manifest("DeskGlaze")).expect("manifest");
            let res_path = out_dir.join("icon.res");
            let res_bytes = build_res(&icons, &group_icon);
            std::fs::write(&res_path, res_bytes).expect("write icon.res");
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        } else {
            // GNU ld 只能安全合并单个 .rsrc COFF 对象，把图标和清单写进同一个 .rsrc 节
            let manifest = new_manifest("DeskGlaze").to_string().into_bytes();
            let (machine, reloc_type) = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
                Ok("x86") => (0x014c_u16, 7_u16),
                Ok("x86_64") => (0x8664_u16, 3_u16),
                Ok("aarch64") => (0xaa64_u16, 2_u16),
                other => panic!("unsupported Windows target arch: {other:?}"),
            };
            let obj_path = out_dir.join("app.o");
            let obj_bytes = build_rsrc_coff(&icons, &group_icon, &manifest, machine, reloc_type);
            std::fs::write(&obj_path, obj_bytes).expect("write app.o");
            println!("cargo:rustc-link-arg-bins={}", obj_path.display());
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn parse_ico(data: &[u8]) -> (Vec<&[u8]>, Vec<u8>) {
    assert!(data.len() >= 6, "icon.ico too short");
    let reserved = read_u16(data, 0);
    let ico_type = read_u16(data, 2);
    let count = read_u16(data, 4) as usize;
    assert!(reserved == 0 && ico_type == 1 && count >= 1, "invalid icon.ico header");
    assert!(data.len() >= 6 + count * 16, "icon.ico directory truncated");

    let mut icons = Vec::with_capacity(count);
    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&0_u16.to_le_bytes());
    group.extend_from_slice(&1_u16.to_le_bytes());
    group.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let e = 6 + i * 16;
        let size = read_u32(data, e + 8) as usize;
        let offset = read_u32(data, e + 12) as usize;
        assert!(size > 0 && offset.checked_add(size).is_some_and(|end| end <= data.len()), "icon.ico entry {i} out of bounds");
        icons.push(&data[offset..offset + size]);
        group.extend_from_slice(&data[e..e + 12]);
        group.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }
    (icons, group)
}

fn push_res_entry(out: &mut Vec<u8>, type_id: u16, res_id: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32_u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes()); // Type ordinal marker
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes()); // Name ordinal marker
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030_u16.to_le_bytes()); // MemoryFlags: MOVEABLE | PURE | DISCARDABLE
    out.extend_from_slice(&(LANG_EN_US as u16).to_le_bytes()); // LanguageId
    out.extend_from_slice(&0_u32.to_le_bytes()); // Version
    out.extend_from_slice(&0_u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn build_res(icons: &[&[u8]], group_icon: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(icons.iter().map(|s| s.len() + 36).sum::<usize>() + group_icon.len() + 96);
    // 32-byte null resource header
    push_res_entry(&mut out, 0x0000, 0x0000, &[]);
    for (i, icon) in icons.iter().enumerate() {
        push_res_entry(&mut out, RT_ICON as u16, (i + 1) as u16, icon);
    }
    push_res_entry(&mut out, RT_GROUP_ICON as u16, 1, group_icon);
    out
}

fn dir_table(id_entries: u16) -> [u8; 16] {
    let mut t = [0_u8; 16];
    t[14..16].copy_from_slice(&id_entries.to_le_bytes());
    t
}

fn dir_id_entry(id: u32, offset: u32, is_dir: bool) -> [u8; 8] {
    let mut e = [0_u8; 8];
    e[0..4].copy_from_slice(&id.to_le_bytes());
    let flag = if is_dir { 0x8000_0000_u32 } else { 0 };
    e[4..8].copy_from_slice(&((offset & 0x7FFF_FFFF) | flag).to_le_bytes());
    e
}

fn data_entry(offset: u32, size: u32) -> [u8; 16] {
    let mut e = [0_u8; 16];
    e[0..4].copy_from_slice(&offset.to_le_bytes());
    e[4..8].copy_from_slice(&size.to_le_bytes());
    e
}

fn build_rsrc_coff(icons: &[&[u8]], group_icon: &[u8], manifest: &[u8], machine: u16, reloc_type: u16) -> Vec<u8> {
    // 目录层级顺序严格按 ID 升序：RT_ICON(3) -> RT_GROUP_ICON(14) -> RT_MANIFEST(24)
    let types: [(u32, Vec<(u32, &[u8])>); 3] = [
        (RT_ICON, icons.iter().enumerate().map(|(i, s)| ((i + 1) as u32, *s)).collect()),
        (RT_GROUP_ICON, vec![(1, group_icon)]),
        (RT_MANIFEST, vec![(1, manifest)]),
    ];

    let total_items: usize = types.iter().map(|(_, items)| items.len()).sum();

    // 计算各区起始偏移（相对 .rsrc 节起点）
    let root_size = 16 + types.len() * 8;
    let mut type_dir_offsets = Vec::with_capacity(types.len());
    let mut cursor = root_size;
    for (_, items) in &types {
        type_dir_offsets.push(cursor as u32);
        cursor += 16 + items.len() * 8;
    }

    let lang_dir_start = cursor;
    cursor += total_items * 24;

    let data_entry_start = cursor;
    cursor += total_items * 16;

    // 数据区按 8 字节对齐
    while cursor % 8 != 0 {
        cursor += 1;
    }

    let mut payload_offsets = Vec::with_capacity(total_items);
    let mut payload_sizes = Vec::with_capacity(total_items);
    for (_, items) in &types {
        for (_, data) in items {
            payload_offsets.push(cursor as u32);
            payload_sizes.push(data.len() as u32);
            cursor += data.len();
            while cursor % 8 != 0 {
                cursor += 1;
            }
        }
    }

    // 填充 .rsrc 节数据
    let mut rsrc = Vec::with_capacity(cursor);
    let mut relocs = Vec::with_capacity(total_items);

    // 根表
    rsrc.extend_from_slice(&dir_table(types.len() as u16));
    for (i, (type_id, _)) in types.iter().enumerate() {
        rsrc.extend_from_slice(&dir_id_entry(*type_id, type_dir_offsets[i], true));
    }

    // 第二级：ID 表
    let mut item_idx = 0usize;
    for (_, items) in &types {
        rsrc.extend_from_slice(&dir_table(items.len() as u16));
        for (res_id, _) in items {
            let lang_off = (lang_dir_start + item_idx * 24) as u32;
            rsrc.extend_from_slice(&dir_id_entry(*res_id, lang_off, true));
            item_idx += 1;
        }
    }

    // 第三级：语言表
    for idx in 0..total_items {
        let de_off = (data_entry_start + idx * 16) as u32;
        rsrc.extend_from_slice(&dir_table(1));
        rsrc.extend_from_slice(&dir_id_entry(LANG_EN_US, de_off, false));
    }

    // IMAGE_RESOURCE_DATA_ENTRY 区
    for idx in 0..total_items {
        relocs.push(rsrc.len() as u32);
        rsrc.extend_from_slice(&data_entry(payload_offsets[idx], payload_sizes[idx]));
    }

    while rsrc.len() % 8 != 0 {
        rsrc.push(0);
    }

    // 数据区
    for (_, items) in &types {
        for (_, data) in items {
            rsrc.extend_from_slice(data);
            while rsrc.len() % 8 != 0 {
                rsrc.push(0);
            }
        }
    }
    assert_eq!(rsrc.len(), cursor);

    // 组装 COFF 对象文件（60 字节头 + .rsrc 数据 + 重定位表 + 符号表 + 4 字节空字符串表）
    let raw_size = rsrc.len() as u32;
    let reloc_count = relocs.len() as u16;
    let ptr_to_raw = 60_u32;
    let ptr_to_relocs = ptr_to_raw + raw_size;
    let ptr_to_symtab = ptr_to_relocs + relocs.len() as u32 * 10;
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32);

    let mut obj = Vec::with_capacity(ptr_to_symtab as usize + 40);
    // COFF file header (20 bytes)
    obj.extend_from_slice(&machine.to_le_bytes());
    obj.extend_from_slice(&1_u16.to_le_bytes()); // NumberOfSections
    obj.extend_from_slice(&timestamp.to_le_bytes());
    obj.extend_from_slice(&ptr_to_symtab.to_le_bytes());
    obj.extend_from_slice(&2_u32.to_le_bytes()); // NumberOfSymbols
    obj.extend_from_slice(&0_u16.to_le_bytes()); // SizeOfOptionalHeader
    obj.extend_from_slice(&0_u16.to_le_bytes()); // Characteristics

    // Section header: .rsrc (40 bytes)
    obj.extend_from_slice(b".rsrc\0\0\0");
    obj.extend_from_slice(&0_u32.to_le_bytes()); // VirtualSize
    obj.extend_from_slice(&0_u32.to_le_bytes()); // VirtualAddress
    obj.extend_from_slice(&raw_size.to_le_bytes());
    obj.extend_from_slice(&ptr_to_raw.to_le_bytes());
    obj.extend_from_slice(&ptr_to_relocs.to_le_bytes());
    obj.extend_from_slice(&0_u32.to_le_bytes()); // PointerToLinenumbers
    obj.extend_from_slice(&reloc_count.to_le_bytes());
    obj.extend_from_slice(&0_u16.to_le_bytes()); // NumberOfLinenumbers
    obj.extend_from_slice(&[0x40, 0, 0x30, 0xc0]); // Characteristics

    // Raw section data
    obj.extend_from_slice(&rsrc);

    // Relocations (ADDR32NB against symbol 0 = .rsrc)
    for addr in relocs {
        obj.extend_from_slice(&addr.to_le_bytes());
        obj.extend_from_slice(&0_u32.to_le_bytes());
        obj.extend_from_slice(&reloc_type.to_le_bytes());
    }

    // Symbol table: .rsrc section symbol + 1 aux symbol
    obj.extend_from_slice(b".rsrc\0\0\0");
    obj.extend_from_slice(&0_u32.to_le_bytes());
    obj.extend_from_slice(&1_u16.to_le_bytes()); // SectionNumber (1-based)
    obj.extend_from_slice(&[0, 0, 3, 1]); // Type=0, StorageClass=STATIC(3), NumberOfAuxSymbols=1
    obj.extend_from_slice(&raw_size.to_le_bytes());
    obj.extend_from_slice(&reloc_count.to_le_bytes());
    obj.extend_from_slice(&[0_u8; 12]);

    // Empty string table
    obj.extend_from_slice(&0_u32.to_le_bytes());
    obj
}
