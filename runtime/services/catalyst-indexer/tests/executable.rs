use cataloger::{
    AdapterRef, Catalog, Error, ProgramVersion, Provenance, SchemaSource,
    executable::{AGAVE_REVISION, ExecutableEvidence, RuntimeEvidence, SBPF_REVISION},
};
use catalyst_indexer::rpc;
use serde_json::Value;
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccount;
use solana_loader_v3_interface::state::UpgradeableLoaderState;
use solana_svm_feature_set::SVMFeatureSet;

mod support;

const CAPTURED: u64 = 509_022_453;

// Devnet's activated features at the capture slot, from a later finalized bank.
fn runtime() -> SVMFeatureSet {
    support::features(support::DEVNET_FEATURES, CAPTURED)
        .runtime(CAPTURED)
        .unwrap()
}

fn elf() -> Vec<u8> {
    let response: Value =
        serde_json::from_str(include_str!("fixtures/devnet-subscriptions-response.json")).unwrap();
    let account: UiAccount =
        serde_json::from_value(response["result"]["value"][1].clone()).unwrap();
    let account: Account = account.to_account().unwrap();
    account.data[UpgradeableLoaderState::size_of_programdata_metadata()..].to_vec()
}

fn evidence() -> ExecutableEvidence {
    serde_json::from_str(include_str!("fixtures/subscriptions-executable.json")).unwrap()
}

fn version() -> ProgramVersion {
    ProgramVersion {
        cluster: "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG".into(),
        program_id: "De1egAFMkMWZSN5rYXRj9CAdheBamobVNubTsi9avR44"
            .parse()
            .unwrap(),
        deployment: "solana:loader-v3:HaYb5J9eXooZuNzN3z6TfuzVDcaTfiDdDPWCFtexFfMg:506642674"
            .into(),
        version: evidence().identity.raw_elf_hash,
        supported_from_slot: 509_022_453,
        supported_until_slot_exclusive: 509_022_454,
        schema: SchemaSource {
            uri: "https://docs.rs/subscriptions/0.5.0".into(),
            revision: "0.5.0".into(),
        },
        adapter: AdapterRef {
            protocol: "subscriptions".into(),
            version: "0.3".into(),
            source: "fixture:adapter".into(),
        },
        provenance: Provenance {
            source: "fixture:finalized-capture".into(),
            revision: evidence().source_revision.unwrap(),
            evidence_reference: "fixture:devnet-subscriptions-response.json".into(),
        },
        executable: Some(evidence()),
    }
}

#[test]
fn captured_elf_matches_the_loaded_golden_and_reproduced_build_hash() {
    let elf = elf();
    let actual = rpc::executable_identity(&elf, &runtime()).unwrap();
    assert_eq!(actual, evidence().identity);
    assert_eq!(actual, rpc::executable_identity(&elf, &runtime()).unwrap());
    assert_eq!(actual.loader_revision, SBPF_REVISION);
    assert_eq!(actual.sbpf_version, 0);
    assert_eq!(
        actual.relocations.into_iter().collect::<Vec<_>>(),
        [(8, 250), (10, 48)]
    );
    let unpadded = elf.iter().rposition(|byte| *byte != 0).unwrap() + 1;
    assert_eq!(
        format!("{:x}", Sha256::digest(&elf[..unpadded])),
        "e705f5a309f84f849b402f20de4bea5f2cc1d1d4f691ba7caabcb07c8b46af51"
    );
    let raw_text = format!("sha256:{:x}", Sha256::digest(&elf[0x120..0x1d3b8]));
    assert_ne!(actual.loaded_text_hash, raw_text);
}

#[test]
fn padding_changes_raw_identity_without_changing_the_loaded_image() {
    let mut changed = elf();
    *changed.last_mut().unwrap() ^= 1;
    let changed = rpc::executable_identity(&changed, &runtime()).unwrap();
    assert_ne!(changed.raw_elf_hash, evidence().identity.raw_elf_hash);
    assert_eq!(
        changed.effective_executable_hash,
        evidence().identity.effective_executable_hash
    );
}

#[test]
fn relocation_metadata_changes_loaded_data_without_changing_raw_code_or_data() {
    let original = elf();
    let mut changed = original.clone();
    // Redirect one real RELATIVE relocation into raw read-only data; this is not deployment evidence.
    changed[0x1e368..0x1e370].copy_from_slice(&0x1d3b8_u64.to_le_bytes());
    assert_eq!(original[0x120..0x1e0f0], changed[0x120..0x1e0f0]);
    let changed = rpc::executable_identity(&changed, &runtime()).unwrap();
    assert_ne!(changed.loaded_ro_hash, evidence().identity.loaded_ro_hash);
    assert_ne!(
        changed.effective_executable_hash,
        evidence().identity.effective_executable_hash
    );
}

#[test]
fn malformed_unknown_versions_and_unknown_relocations_fail_closed() {
    for bytes in [&[][..], b"not an ELF", &elf()[..64]] {
        assert!(rpc::executable_identity(bytes, &runtime()).is_err());
    }
    for flags in [1_u32, 2, 4, 5, u32::MAX] {
        let mut changed = elf();
        changed[48..52].copy_from_slice(&flags.to_le_bytes());
        assert!(
            rpc::executable_identity(&changed, &runtime()).is_err(),
            "flags {flags}"
        );
    }
    let mut changed = elf();
    changed[0x1e370..0x1e374].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(rpc::executable_identity(&changed, &runtime()).is_err());
    let mut changed = elf();
    changed[0x1e368..0x1e370].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(rpc::executable_identity(&changed, &runtime()).is_err());
}

#[test]
fn raw_identity_and_local_loading_cannot_establish_live_execution_support() {
    let mut version = version();
    let evidence = evidence();
    assert_eq!(
        version.verify_execution(
            evidence.programdata_address,
            evidence.observed_slot,
            &evidence.identity
        ),
        Err(Error::InsufficientExecutableEvidence)
    );
    version.executable = None;
    assert_eq!(
        version.verify_execution(
            evidence.programdata_address,
            evidence.observed_slot,
            &evidence.identity
        ),
        Err(Error::InsufficientExecutableEvidence)
    );
    assert!(
        Catalog::new(vec![version.clone()])
            .unwrap()
            .resolve(
                &version.cluster,
                &version.program_id,
                evidence.observed_slot,
                None
            )
            .is_ok()
    );
}

#[test]
fn independent_runtime_attestation_is_required_and_cannot_cross_an_upgrade() {
    let mut version = version();
    let evidence = evidence();
    // Exercise the operator-attestation contract, without claiming that devnet supplied this witness.
    version.executable.as_mut().unwrap().runtime = Some(RuntimeEvidence {
        revision: AGAVE_REVISION.into(),
        environment_hash: evidence.identity.environment_hash.clone(),
        evidence_reference: "fixture:operator-runtime-attestation".into(),
    });
    assert_eq!(
        version.verify_execution(
            evidence.programdata_address,
            evidence.observed_slot,
            &evidence.identity
        ),
        Ok(())
    );
    for field in 0..6 {
        let mut unknown = version.clone();
        let record = unknown.executable.as_mut().unwrap();
        match field {
            0 => record.identity.effective_executable_hash.push('0'),
            1 => record.runtime.as_mut().unwrap().revision = "unknown".into(),
            2 => record.runtime.as_mut().unwrap().environment_hash.push('0'),
            3 => record.programdata_address = Default::default(),
            4 => record.source_revision = None,
            _ => record.build_toolchain = None,
        }
        assert!(
            unknown
                .verify_execution(
                    evidence.programdata_address,
                    evidence.observed_slot,
                    &evidence.identity
                )
                .is_err()
        );
    }
    let mut upgraded = elf();
    *upgraded.last_mut().unwrap() ^= 1;
    let upgraded = rpc::executable_identity(&upgraded, &runtime()).unwrap();
    assert_eq!(
        version.verify_execution(
            evidence.programdata_address,
            evidence.observed_slot,
            &upgraded
        ),
        Err(Error::UnsupportedVersion)
    );
    assert!(
        version
            .verify_execution(
                evidence.programdata_address,
                evidence.observed_slot + 1,
                &evidence.identity
            )
            .is_err()
    );
    assert!(
        version
            .verify_execution(
                evidence.programdata_address,
                evidence.observed_slot - 1,
                &evidence.identity
            )
            .is_err()
    );
}

#[test]
fn pinned_static_loader_path_does_not_invent_relocations() {
    // sbpf 0.23 strict layout: one executable program header at the bytecode region.
    let mut elf = vec![0_u8; 144];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (offset, value) in [
        (16, 3_u16),
        (18, 247),
        (52, 64),
        (54, 56),
        (56, 1),
        (58, 64),
        (60, 1),
    ] {
        elf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    elf[20..24].copy_from_slice(&1_u32.to_le_bytes());
    elf[24..32].copy_from_slice(&(1_u64 << 32).to_le_bytes());
    elf[32..40].copy_from_slice(&64_u64.to_le_bytes());
    elf[48..52].copy_from_slice(&3_u32.to_le_bytes());
    elf[64..68].copy_from_slice(&1_u32.to_le_bytes());
    elf[68..72].copy_from_slice(&1_u32.to_le_bytes());
    for (field, value) in [
        (8, 120_u64),
        (16, 1 << 32),
        (24, 1 << 32),
        (32, 24),
        (40, 24),
    ] {
        elf[64 + field..64 + field + 8].copy_from_slice(&value.to_le_bytes());
    }
    elf[120..144].copy_from_slice(&[
        0xb7, 0, 0, 0, 0, 0, 0, 0, 0xb7, 0, 0, 0, 0, 0, 0, 0, 0x95, 0, 0, 0, 0, 0, 0, 0,
    ]);
    let identity = rpc::executable_identity(&elf, &runtime()).unwrap();
    assert_eq!(identity.sbpf_version, 3);
    assert!(identity.relocations.is_empty());
    assert_eq!(
        identity.loaded_text_hash,
        format!("sha256:{:x}", Sha256::digest(&elf[120..144]))
    );
}

/// Exact 2-PHDR `lean-svm` sBPF v3 `.so` emitter mirroring `LeanSVM.SBPF.ELF.emitElf`:
/// 64B Ehdr (`e_machine = 247`, `e_flags = 3`, `e_phnum = 2`, `e_shnum = 4`),
/// PHDR[0] `PF_R` @ `0x0` (8-byte null-guard prefix + `.rodata` padded to 8B),
/// PHDR[1] `PF_X` @ `0x100000000` (`.text`), `.shstrtab`, and 4 `Elf64_Shdr` entries.
fn build_lean_svm_two_phdr_v3_elf(rodata: &[u8], text: &[u8]) -> (Vec<u8>, Vec<u8>) {
    assert!(!rodata.is_empty());
    assert_eq!(text.len() % 8, 0);

    let align_up = |n: usize, a: usize| ((n + a - 1) / a) * a;
    let mut rodata_padded = vec![0u8; 8];
    rodata_padded.extend_from_slice(rodata);
    rodata_padded.resize(align_up(rodata_padded.len(), 8), 0);

    let phnum: u16 = 2;
    let ph_end: usize = 64 + 56 * (phnum as usize); // 176
    let rodata_off: usize = ph_end;
    let rodata_size: usize = rodata_padded.len();
    let text_off: usize = rodata_off + rodata_size;
    let text_size: usize = text.len();

    let mut shstrtab = vec![0u8];
    let rodata_name_off = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".rodata\0");
    let text_name_off = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".text\0");
    let shstrtab_name_off = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");

    let shstrtab_off = align_up(text_off + text_size, 8);
    let shoff = align_up(shstrtab_off + shstrtab.len(), 8);
    let shnum: u16 = 4;
    let shstrndx: u16 = 3;

    let mut out = Vec::with_capacity(shoff + (shnum as usize) * 64);
    // Elf64_Ehdr (64B)
    out.extend_from_slice(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00");
    out.extend_from_slice(&3_u16.to_le_bytes()); // e_type = ET_DYN
    out.extend_from_slice(&247_u16.to_le_bytes()); // e_machine = EM_BPF
    out.extend_from_slice(&1_u32.to_le_bytes()); // e_version
    out.extend_from_slice(&0x100000000_u64.to_le_bytes()); // e_entry
    out.extend_from_slice(&64_u64.to_le_bytes()); // e_phoff
    out.extend_from_slice(&(shoff as u64).to_le_bytes()); // e_shoff
    out.extend_from_slice(&3_u32.to_le_bytes()); // e_flags = SBPFVersion::V3
    out.extend_from_slice(&64_u16.to_le_bytes()); // e_ehsize
    out.extend_from_slice(&56_u16.to_le_bytes()); // e_phentsize
    out.extend_from_slice(&phnum.to_le_bytes()); // e_phnum = 2
    out.extend_from_slice(&64_u16.to_le_bytes()); // e_shentsize
    out.extend_from_slice(&shnum.to_le_bytes()); // e_shnum = 4
    out.extend_from_slice(&shstrndx.to_le_bytes()); // e_shstrndx = 3

    let push_phdr = |buf: &mut Vec<u8>, p_flags: u32, off: usize, vaddr: u64, sz: usize| {
        buf.extend_from_slice(&1_u32.to_le_bytes()); // PT_LOAD
        buf.extend_from_slice(&p_flags.to_le_bytes());
        buf.extend_from_slice(&(off as u64).to_le_bytes());
        buf.extend_from_slice(&vaddr.to_le_bytes());
        buf.extend_from_slice(&vaddr.to_le_bytes());
        buf.extend_from_slice(&(sz as u64).to_le_bytes());
        buf.extend_from_slice(&(sz as u64).to_le_bytes());
        buf.extend_from_slice(&8_u64.to_le_bytes());
    };
    push_phdr(&mut out, 4, rodata_off, 0x0, rodata_size); // PF_R @ MM_RODATA_START
    push_phdr(&mut out, 1, text_off, 0x100000000, text_size); // PF_X @ MM_BYTECODE_START

    out.extend_from_slice(&rodata_padded);
    out.extend_from_slice(text);
    out.resize(shstrtab_off, 0);
    out.extend_from_slice(&shstrtab);
    out.resize(shoff, 0);

    let push_shdr = |buf: &mut Vec<u8>,
                     name: u32,
                     sh_type: u32,
                     flags: u64,
                     addr: u64,
                     off: usize,
                     sz: usize,
                     align: u64| {
        buf.extend_from_slice(&name.to_le_bytes());
        buf.extend_from_slice(&sh_type.to_le_bytes());
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(&addr.to_le_bytes());
        buf.extend_from_slice(&(off as u64).to_le_bytes());
        buf.extend_from_slice(&(sz as u64).to_le_bytes());
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&align.to_le_bytes());
        buf.extend_from_slice(&0_u64.to_le_bytes());
    };
    push_shdr(&mut out, 0, 0, 0, 0, 0, 0, 0); // NULL
    push_shdr(&mut out, rodata_name_off, 1, 2, 0x0, rodata_off, rodata_size, 8); // .rodata
    push_shdr(&mut out, text_name_off, 1, 6, 0x100000000, text_off, text_size, 8); // .text
    push_shdr(
        &mut out,
        shstrtab_name_off,
        3,
        0,
        0,
        shstrtab_off,
        shstrtab.len(),
        1,
    ); // .shstrtab
    (out, rodata_padded)
}

#[test]
fn lean_svm_two_phdr_sbpf_v3_elf_with_programdata_padding_verifies_and_matches_unpadded_hash() {
    let text: [u8; 24] = [
        0xb7, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov64 r0, 0
        0xb7, 0x01, 0x00, 0x00, 0x2a, 0x00, 0x00, 0x00, // mov64 r1, 42
        0x95, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // exit
    ];
    let (unpadded_elf, rodata_padded) =
        build_lean_svm_two_phdr_v3_elf(b"velon-lean-svm-certified-rodata", &text);

    // Simulate Loader-v3 ProgramData allocation slack (512 trailing zero bytes).
    let mut padded_elf = unpadded_elf.clone();
    padded_elf.resize(unpadded_elf.len() + 512, 0);

    let unpadded_id = rpc::executable_identity(&unpadded_elf, &runtime()).unwrap();
    let padded_id = rpc::executable_identity(&padded_elf, &runtime()).unwrap();

    assert_eq!(padded_id.sbpf_version, 3);
    assert!(padded_id.relocations.is_empty());
    assert_eq!(
        padded_id.loaded_text_hash,
        format!("sha256:{:x}", Sha256::digest(&text))
    );
    assert_eq!(
        padded_id.loaded_ro_hash,
        format!("sha256:{:x}", Sha256::digest(&rodata_padded))
    );
    // Padding changes raw_elf_hash, leaves loaded image identical, and unpadded_elf_hash matches.
    assert_ne!(padded_id.raw_elf_hash, unpadded_id.raw_elf_hash);
    assert_eq!(
        padded_id.effective_executable_hash,
        unpadded_id.effective_executable_hash
    );
    assert_eq!(
        cataloger::executable::unpadded_elf_hash(&padded_elf),
        cataloger::executable::unpadded_elf_hash(&unpadded_elf)
    );
    assert_eq!(
        cataloger::executable::unpadded_elf_hash(&elf()),
        "sha256:e705f5a309f84f849b402f20de4bea5f2cc1d1d4f691ba7caabcb07c8b46af51"
    );
}
