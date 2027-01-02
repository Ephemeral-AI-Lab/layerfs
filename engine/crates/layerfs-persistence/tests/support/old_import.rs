//! The rows an import of a version before layerfs-project#544 kept in the three
//! `init_*` tables, as it leaves them when it is killed after its scan.
#![allow(dead_code)]
use std::fmt::Write;

pub const TABLES: [&str; 3] = ["init_operation", "init_entry", "init_host_file"];

/// SQL that adds one operation: the source's root folder and `files` files in
/// it, so 1, `files + 1` and `files` rows in [`TABLES`].
pub fn rows(postgres: bool, stack: [u8; 16], files: u64) -> String {
    let blob = |bytes: &[u8]| {
        let hex = layerfs_content::object::hex::hex(bytes);
        match postgres {
            true => format!("'\\x{hex}'::bytea"),
            false => format!("X'{hex}'"),
        }
    };
    let metadata = |mode: u32| {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&mode.to_be_bytes());
        blob(&bytes)
    };
    let (own, source) = ("(SELECT max(operation_id) FROM init_operation)", b"/source");
    let (mut sql, mut held) = (String::new(), source.len() + 32);
    for file in 1..=files {
        let name = format!("f{file:06}");
        let path = format!("/source/{name}");
        held += name.len() + 32 + path.len() + 60;
        write!(
            sql,
            "INSERT INTO init_entry(operation_id,parent_position,name,position,kind,\
             canonical_position,metadata_root) VALUES({own},0,{},{file},1,{file},{});\
             INSERT INTO init_host_file(operation_id,canonical_position,device,inode,evidence,\
             host_path) VALUES({own},{file},{},{},{},{});",
            blob(name.as_bytes()),
            metadata(0o644),
            blob(&1_u64.to_be_bytes()),
            blob(&file.to_be_bytes()),
            blob(&[7; 44]),
            blob(path.as_bytes()),
        )
        .unwrap();
    }
    let count = 1 + 2 * files;
    format!(
        "INSERT INTO init_operation(owner_epoch,phase,source_device,source_inode,stack_id,scope,\
         held_rows,held_bytes,peak_rows,peak_bytes) \
         VALUES(999,1,{},{},{},{},{count},{held},{count},{held});\
         INSERT INTO init_entry(operation_id,parent_position,name,position,kind,metadata_root,\
         host_path) VALUES({own},-1,{},0,2,{},{});{sql}",
        blob(&1_u64.to_be_bytes()),
        blob(&2_u64.to_be_bytes()),
        blob(&stack),
        blob(&[5; 32]),
        blob(b""),
        metadata(0o755),
        blob(source),
    )
}
