/-
  Reproducible certified build driver for `Examples.VelonSpendingKernel`.
  Invokes `LeanSVM.Compiler.compileEntrypointCertifiedCore` (all 3 kernel-verified
  passes: `certifyLoweredProg`, `validateOptProgram`, `validateProgramRefinement`,
  plus independent ELF `.text` / `.rodata` reassembly verification) and writes the
  certified pre-peephole sBPF v3 `.so` binary and canonical SHA-256 certificate JSON.
-/
import Lean
import LeanSVM.Compiler.CertifyBase
import LeanSVM.Compiler.CertificateCanonical
import LeanSVM.Compiler.CertificateSHA256

open Lean
open LeanSVM.Compiler
open LeanSVM.Compiler.CertificateCanonical
open LeanSVM.Compiler.CertificateSHA256

def main (args : List String) : IO UInt32 := do
  let (soPath, certPath, sourcePath, leanSvmCommit) ← match args with
    | [so, cert, src, commit] => pure (System.FilePath.mk so, System.FilePath.mk cert, System.FilePath.mk src, commit)
    | _ =>
      IO.eprintln "usage: CertifyBuild <out.so> <out.cert.json> <source.lean> <lean_svm_commit>"
      return 1

  initSearchPath (← findSysroot)
  let lakeLib : System.FilePath := ".lake/build/lib/lean"
  let sp ← searchPathRef.get
  searchPathRef.set (lakeLib :: sp)

  let modName : Name := `Examples.VelonSpendingKernel
  let declName : Name := `Examples.VelonSpendingKernel.entrypoint
  let env ← importModules #[{ module := modName }] {}

  match compileEntrypointCertifiedCore env declName true with
  | .error err =>
    IO.eprintln s!"certified compilation failed: {err}"
    return 1
  | .ok res =>
    unless res.lowerValid && res.optValid && res.refinementValid do
      IO.eprintln "certified compilation invariant failed: certificate flags not all true"
      return 1
    if let some parent := soPath.parent then IO.FS.createDirAll parent
    if let some parent := certPath.parent then IO.FS.createDirAll parent
    IO.FS.writeBinFile soPath res.elfBytes
    let srcBytes ← IO.FS.readBinFile sourcePath
    let sourceHex := toHex (sha256 srcBytes)
    let elfHex := toHex (sha256 res.elfBytes)
    let rawIrHex := toHex (hashProgram res.rawProg)
    let optIrHex := toHex (hashProgram res.optProg)
    let textHex := toHex (hashInsns res.insns)
    let rodataHex := toHex (sha256 res.optProg.rodata)
    let optCertHex := toHex (hashOptProgramCert res.optCert)
    let allocCertHex := toHex (hashAllocCerts res.entryCert res.helperCerts)
    let json := "{\n" ++
      s!"  \"entry_name\": \"{res.entryName}\",\n" ++
      "  \"verifier_kind\": \"lean-svm\",\n" ++
      "  \"lean_toolchain\": \"leanprover/lean4:v4.36.0\",\n" ++
      "  \"lean_svm_repo\": \"https://github.com/aeyakovenko/lean-svm\",\n" ++
      s!"  \"lean_svm_commit\": \"{leanSvmCommit}\",\n" ++
      "  \"sbpf_version\": 3,\n" ++
      s!"  \"lower_valid\": {res.lowerValid},\n" ++
      s!"  \"opt_valid\": {res.optValid},\n" ++
      s!"  \"refinement_valid\": {res.refinementValid},\n" ++
      s!"  \"opt_steps_count\": {res.optStepsCount},\n" ++
      s!"  \"insn_count\": {res.insnCount},\n" ++
      s!"  \"text_bytes\": {res.textBytes},\n" ++
      s!"  \"rodata_bytes\": {res.rodataBytes},\n" ++
      s!"  \"stack_bytes\": {res.stackBytes},\n" ++
      s!"  \"spill_count\": {res.spillCount},\n" ++
      s!"  \"helper_count\": {res.helperCount},\n" ++
      s!"  \"elf_size\": {res.elfSize},\n" ++
      s!"  \"source_sha256\": \"sha256:{sourceHex}\",\n" ++
      s!"  \"elf_sha256\": \"sha256:{elfHex}\",\n" ++
      s!"  \"raw_ir_sha256\": \"sha256:{rawIrHex}\",\n" ++
      s!"  \"opt_ir_sha256\": \"sha256:{optIrHex}\",\n" ++
      s!"  \"text_sha256\": \"sha256:{textHex}\",\n" ++
      s!"  \"rodata_sha256\": \"sha256:{rodataHex}\",\n" ++
      s!"  \"opt_cert_sha256\": \"sha256:{optCertHex}\",\n" ++
      s!"  \"alloc_cert_sha256\": \"sha256:{allocCertHex}\",\n" ++
      "  \"proof_axioms\": [\"propext\", \"Classical.choice\", \"Quot.sound\"],\n" ++
      "  \"proof_theorems\": [\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_consume_spec\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_consume_respects_cap\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_revoked_blocks_consume\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_expired_blocks_consume\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_overcap_blocks_consume\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_revoke_spec\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_revoked_blocks_reinitialize\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_consume_live\",\n" ++
      "    \"Examples.VelonSpendingKernel.velonKernel_revoke_live\"\n" ++
      "  ]\n" ++
      "}\n"
    IO.FS.writeFile certPath json
    IO.println s!"Certified ELF built: {soPath} ({res.elfSize} bytes, {res.insnCount} sBPF v3 insns, {res.optStepsCount} opt steps)"
    IO.println s!"  elf_sha256 : sha256:{elfHex}"
    IO.println s!"  cert_json  : {certPath}"
    return 0
