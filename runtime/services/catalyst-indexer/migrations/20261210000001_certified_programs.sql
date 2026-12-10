CREATE TABLE IF NOT EXISTS certified_programs (
    id TEXT PRIMARY KEY,
    cluster TEXT NOT NULL,
    program_id TEXT NOT NULL,
    label TEXT NOT NULL,
    verifier_kind TEXT NOT NULL,
    expected_unpadded_elf_hash TEXT NOT NULL,
    expected_loaded_text_hash TEXT NOT NULL,
    expected_loaded_ro_hash TEXT NOT NULL,
    expected_sbpf_version INTEGER NOT NULL,
    source_repo TEXT NOT NULL,
    source_commit TEXT NOT NULL,
    toolchain TEXT NOT NULL,
    proof_theorem TEXT,
    proof_axioms_json TEXT,
    equiv_commit TEXT,
    artifact_url TEXT,
    registered_by_tenant TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS certified_programs_cluster_program
    ON certified_programs (cluster, program_id);
