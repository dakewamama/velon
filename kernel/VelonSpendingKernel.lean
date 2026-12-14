/-
  Examples.VelonSpendingKernel
  Formally verified Solana sBPF v3 Spending Authority Kernel for Velon (Door 3).

  Accounts (enforced non-duplicate via `Input.parseStrict2`):
    0. `[writable]` Spending authority state account (owned by this program, exact 96 bytes)
    1. `[signer]`   Authority signer (`owner` for Initialize/Revoke, `delegate` for Consume)

  State Account Layout (96 bytes, 8-byte aligned):
    [0..32]   owner       : Pubkey (32 bytes, immutable after Initialize)
    [32..64]  delegate    : Pubkey (32 bytes, immutable after Initialize)
    [64..72]  cap         : u64 LE (cumulative spend ceiling)
    [72..80]  spent       : u64 LE (monotonic cumulative amount consumed)
    [80..88]  expiry_slot : u64 LE (0 = no expiry; otherwise requires Clock.slot < expiry_slot)
    [88..96]  flags       : u64 LE (0 = uninitialized, 1 = active, 3 = permanently revoked)

  Instructions:
    op = 1 (49 bytes): Initialize
      [0]       : u8 = 1
      [1..33]   : delegate Pubkey
      [33..41]  : cap u64 LE
      [41..49]  : expiry_slot u64 LE
    op = 2 (9 bytes): Consume (reads live on-chain slot via `sol_get_clock_sysvar`)
      [0]       : u8 = 2
      [1..9]    : amount u64 LE
    op = 3 (1 byte): Revoke (permanent owner kill-switch)
      [0]       : u8 = 3
-/
import LeanSVM.Types
import LeanSVM.Runtime
import LeanSVM.Input
import LeanSVM.Verify

open LeanSVM

namespace Examples.VelonSpendingKernel

abbrev stateSize     : UInt64 := 96
abbrev offOwner      : UInt64 := 0
abbrev offDelegate   : UInt64 := 32
abbrev offCap        : UInt64 := 64
abbrev offSpent      : UInt64 := 72
abbrev offExpirySlot : UInt64 := 80
abbrev offFlags      : UInt64 := 88

abbrev flagUninit    : UInt64 := 0
abbrev flagActive    : UInt64 := 1
abbrev flagRevoked   : UInt64 := 3

abbrev opInitialize  : UInt8 := 1
abbrev opConsume     : UInt8 := 2
abbrev opRevoke      : UInt8 := 3

/-- Initialize a 96-byte uninitialized state account owned by this program. -/
@[inline] def processInitialize (state authority : AccountView) (progId ixPtr : Ptr) (ixLen : UInt64) :
    SolanaM Unit := do
  let writable ← AccountView.isWritable state
  SolanaM.require writable Err.invalidAccountData
  let owned ← pubkeyEq (AccountView.ownerPtr state) progId
  SolanaM.require owned Err.illegalOwner
  let dlen ← AccountView.dataLen state
  SolanaM.require (dlen == stateSize) Err.invalidAccountData
  let signed ← AccountView.isSigner authority
  SolanaM.require signed Err.missingRequiredSignature
  let flags ← AccountView.readDataU64 state offFlags
  SolanaM.require (flags == flagUninit) Err.accountAlreadyInitialized
  SolanaM.require (ixLen >= 49) Err.invalidInstructionData
  let cap ← loadU64 ixPtr 33
  let expirySlot ← loadU64 ixPtr 41
  pubkeyCopy (AccountView.dataPtr state + offOwner) (AccountView.keyPtr authority)
  pubkeyCopy (AccountView.dataPtr state + offDelegate) (ixPtr + 1)
  AccountView.writeDataU64 state offCap cap
  AccountView.writeDataU64 state offSpent 0
  AccountView.writeDataU64 state offExpirySlot expirySlot
  AccountView.writeDataU64 state offFlags flagActive

/-- Consume `amount` against an active, non-expired spending authority signed by `delegate`. -/
@[inline] def processConsume (state authority : AccountView) (progId : Ptr) (amount curSlot : UInt64) :
    SolanaM Unit := do
  let writable ← AccountView.isWritable state
  SolanaM.require writable Err.invalidAccountData
  let owned ← pubkeyEq (AccountView.ownerPtr state) progId
  SolanaM.require owned Err.illegalOwner
  let dlen ← AccountView.dataLen state
  SolanaM.require (dlen == stateSize) Err.invalidAccountData
  let signed ← AccountView.isSigner authority
  SolanaM.require signed Err.missingRequiredSignature
  let delOk ← pubkeyEq (AccountView.dataPtr state + offDelegate) (AccountView.keyPtr authority)
  SolanaM.require delOk Err.illegalOwner
  let flags ← AccountView.readDataU64 state offFlags
  SolanaM.require (flags == flagActive) Err.invalidAccountData
  let expirySlot ← AccountView.readDataU64 state offExpirySlot
  SolanaM.require (expirySlot == 0 || curSlot < expirySlot) Err.invalidArgument
  let cap ← AccountView.readDataU64 state offCap
  let spent ← AccountView.readDataU64 state offSpent
  let next ← checkedAdd64 spent amount
  SolanaM.require (next <= cap) Err.insufficientFunds
  AccountView.writeDataU64 state offSpent next

/-- Permanently revoke an active spending authority; only `owner` may invoke. -/
@[inline] def processRevoke (state authority : AccountView) (progId : Ptr) :
    SolanaM Unit := do
  let writable ← AccountView.isWritable state
  SolanaM.require writable Err.invalidAccountData
  let owned ← pubkeyEq (AccountView.ownerPtr state) progId
  SolanaM.require owned Err.illegalOwner
  let dlen ← AccountView.dataLen state
  SolanaM.require (dlen == stateSize) Err.invalidAccountData
  let signed ← AccountView.isSigner authority
  SolanaM.require signed Err.missingRequiredSignature
  let ownerOk ← pubkeyEq (AccountView.dataPtr state + offOwner) (AccountView.keyPtr authority)
  SolanaM.require ownerOk Err.illegalOwner
  let flags ← AccountView.readDataU64 state offFlags
  SolanaM.require (flags == flagActive) Err.invalidAccountData
  AccountView.writeDataU64 state offFlags flagRevoked

/-- Production Solana sBPF v3 entrypoint compiled via `lean-svm` certified compiler. -/
def entrypoint (input : Ptr) : SolanaM Unit := do
  let (state, authority, ix, progId) ← Input.parseStrict2 input
  SolanaM.require (ix.len >= 1) Err.invalidInstructionData
  let op ← loadU8 ix.ptr 0
  if op == opInitialize then
    processInitialize state authority progId ix.ptr ix.len
  else if op == opConsume then
    SolanaM.require (ix.len >= 9) Err.invalidInstructionData
    let amount ← loadU64 ix.ptr 1
    let curSlot ← getClockSlot
    processConsume state authority progId amount curSlot
  else if op == opRevoke then
    processRevoke state authority progId
  else
    SolanaM.fail Err.invalidInstructionData

/-! ### Formal Verification (Zero `sorry`, Strictly Standard Lean Axioms) -/

/-- Predicate expressing 32-byte pubkey equality at two memory pointers in state `s`. -/
def pubkeyEqAt (s : SvmState) (p1 p2 : Ptr) : Prop :=
  s.readU64 p1 = s.readU64 p2 ∧
  s.readU64 (p1 + 8) = s.readU64 (p2 + 8) ∧
  s.readU64 (p1 + 16) = s.readU64 (p2 + 16) ∧
  s.readU64 (p1 + 24) = s.readU64 (p2 + 24)

private theorem eq_of_not_bne {a b : UInt64} (h : ¬((a != b) = true)) : a = b := by
  by_cases heq : a = b
  · exact heq
  · exact absurd (bne_iff_ne.mpr heq) h

/-- Complete safety and fail-closed characterization of `processConsume`:
    every execution either fails with unchanged state (`code != 0 /\ s' = s`), OR succeeds
    only when signed by `delegate`, active (`flags = 1`), unexpired (`expiry = 0 \/ curSlot < expiry`),
    overflow-free and within cap (`oldSpent <= oldSpent + amount <= cap`), and modifies ONLY
    the `spent` word at offset `offSpent` (72), preserving all other bytes in memory. -/
theorem velonKernel_consume_spec
    (state authority progId amount curSlot : UInt64) (s : SvmState) :
    let (code, s') := SolanaM.runEntry (processConsume state authority progId amount curSlot) s
    (code ≠ 0 ∧ s' = s) ∨
    (code = 0 ∧
      s.readU8 (authority + ABI.accIsSignerOffset) ≠ 0 ∧
      pubkeyEqAt s (state + ABI.accDataOffset + offDelegate) (authority + ABI.accKeyOffset) ∧
      s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagActive ∧
      (s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) = 0 ∨
        curSlot < s.readU64 (state + (ABI.accDataOffset + offExpirySlot))) ∧
      s.readU64 (state + (ABI.accDataOffset + offSpent)) ≤
        s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount ∧
      s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount ≤
        s.readU64 (state + (ABI.accDataOffset + offCap)) ∧
      s' = s.writeU64 (state + (ABI.accDataOffset + offSpent))
        (s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount)) := by
  unfold SolanaM.runEntry processConsume
  unfold AccountView.isWritable AccountView.ownerPtr AccountView.dataLen AccountView.isSigner
    AccountView.dataPtr AccountView.keyPtr AccountView.readDataU64 AccountView.writeDataU64
    pubkeyEq checkedAdd64 rawLoadU8 rawLoadU64 rawStoreU64
  by_cases hw : (s.readU8 (state + ABI.accIsWritableOffset) != 0) = true
  · by_cases ho0 : (s.readU64 (state + ABI.accOwnerOffset) != s.readU64 progId) = true
    · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
        hw, ho0, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
    · by_cases ho1 : (s.readU64 (state + ABI.accOwnerOffset + 8) != s.readU64 (progId + 8)) = true
      · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
          hw, ho0, ho1, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
      · by_cases ho2 : (s.readU64 (state + ABI.accOwnerOffset + 16) != s.readU64 (progId + 16)) = true
        · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
            hw, ho0, ho1, ho2, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
        · by_cases ho3 : (s.readU64 (state + ABI.accOwnerOffset + 24) == s.readU64 (progId + 24)) = true
          · by_cases hd : (s.readU64 (state + ABI.accDataLenOffset) == stateSize) = true
            · by_cases hs : (s.readU8 (authority + ABI.accIsSignerOffset) != 0) = true
              · by_cases hd0 : (s.readU64 (state + ABI.accDataOffset + offDelegate) != s.readU64 (authority + ABI.accKeyOffset)) = true
                · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                    hw, ho0, ho1, ho2, ho3, hd, hs, hd0, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                · by_cases hd1 : (s.readU64 (state + ABI.accDataOffset + offDelegate + 8) != s.readU64 (authority + ABI.accKeyOffset + 8)) = true
                  · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                      hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                  · by_cases hd2 : (s.readU64 (state + ABI.accDataOffset + offDelegate + 16) != s.readU64 (authority + ABI.accKeyOffset + 16)) = true
                    · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                        hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                    · by_cases hd3 : (s.readU64 (state + ABI.accDataOffset + offDelegate + 24) == s.readU64 (authority + ABI.accKeyOffset + 24)) = true
                      · by_cases hf : (s.readU64 (state + (ABI.accDataOffset + offFlags)) == flagActive) = true
                        · by_cases hexp : ((s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) == 0) ||
                            decide (curSlot < s.readU64 (state + (ABI.accDataOffset + offExpirySlot)))) = true
                          · by_cases hovf : s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount ≥
                              s.readU64 (state + (ABI.accDataOffset + offSpent))
                            · by_cases hcap : s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount ≤
                                s.readU64 (state + (ABI.accDataOffset + offCap))
                              · right
                                have hsNe : s.readU8 (authority + ABI.accIsSignerOffset) ≠ 0 :=
                                  bne_iff_ne.mp hs
                                have hpk : pubkeyEqAt s (state + ABI.accDataOffset + offDelegate) (authority + ABI.accKeyOffset) :=
                                  ⟨eq_of_not_bne hd0, eq_of_not_bne hd1, eq_of_not_bne hd2, beq_iff_eq.mp hd3⟩
                                have hfEq : s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagActive :=
                                  beq_iff_eq.mp hf
                                have hexpProp : s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) = 0 ∨
                                    curSlot < s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) := by
                                  rcases Bool.or_eq_true_iff.mp hexp with hz | hlt
                                  · exact Or.inl (beq_iff_eq.mp hz)
                                  · exact Or.inr (of_decide_eq_true hlt)
                                simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require,
                                  hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3, hf, hexp, hovf, hcap,
                                  decide_true, Bool.false_eq_true, ↓reduceIte]
                                exact ⟨trivial, hsNe, hpk, hfEq, hexpProp, trivial, trivial, trivial⟩
                              · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                                  hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3, hf, hexp, hovf, hcap,
                                  decide_true, decide_false, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                            · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                                hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3, hf, hexp, hovf,
                                decide_false, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                          · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                              hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3, hf, hexp,
                              Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                        · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                            hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3, hf,
                            Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                      · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                          hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3,
                          Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
              · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                  hw, ho0, ho1, ho2, ho3, hd, hs, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
            · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                hw, ho0, ho1, ho2, ho3, hd, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
          · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
              hw, ho0, ho1, ho2, ho3, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
  · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
      hw, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩

/-- Theorem 1 (Cap Enforcement & Frame Safety): Any successful `Consume` increases `spent`
    monotonically without overflow, never exceeds `cap`, and writes ONLY `offSpent`. -/
theorem velonKernel_consume_respects_cap
    (state authority progId amount curSlot : UInt64) (s s' : SvmState)
    (hOk : SolanaM.runEntry (processConsume state authority progId amount curSlot) s = (0, s')) :
    let oldSpent := s.readU64 (state + (ABI.accDataOffset + offSpent))
    let newSpent := oldSpent + amount
    oldSpent ≤ newSpent ∧
    newSpent ≤ s.readU64 (state + (ABI.accDataOffset + offCap)) ∧
    s' = s.writeU64 (state + (ABI.accDataOffset + offSpent)) newSpent := by
  have h := velonKernel_consume_spec state authority progId amount curSlot s
  rw [hOk] at h
  rcases h with ⟨hNe, _⟩ | ⟨_, _, _, _, _, hMono, hCap, hFrame⟩
  · exact absurd rfl hNe
  · exact ⟨hMono, hCap, hFrame⟩

/-- Theorem 2 (Kill-Switch Soundness): Once `flags = flagRevoked` (3), `Consume` unconditionally
    fails with unchanged state `s`. -/
theorem velonKernel_revoked_blocks_consume
    (state authority progId amount curSlot : UInt64) (s : SvmState)
    (hRev : s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagRevoked) :
    let (code, s') := SolanaM.runEntry (processConsume state authority progId amount curSlot) s
    code ≠ 0 ∧ s' = s := by
  have h := velonKernel_consume_spec state authority progId amount curSlot s
  rcases h with hFail | ⟨_, _, _, hAct, _, _, _, _⟩
  · exact hFail
  · rw [hRev] at hAct
    exact absurd hAct (by decide)

/-- Theorem 3 (Session Expiry Soundness): When `expiry_slot != 0` and `curSlot >= expiry_slot`,
    `Consume` unconditionally fails with unchanged state `s`. -/
theorem velonKernel_expired_blocks_consume
    (state authority progId amount curSlot : UInt64) (s : SvmState)
    (hNz : s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) ≠ 0)
    (hExp : curSlot ≥ s.readU64 (state + (ABI.accDataOffset + offExpirySlot))) :
    let (code, s') := SolanaM.runEntry (processConsume state authority progId amount curSlot) s
    code ≠ 0 ∧ s' = s := by
  have h := velonKernel_consume_spec state authority progId amount curSlot s
  rcases h with hFail | ⟨_, _, _, _, hValid, _, _, _⟩
  · exact hFail
  · rcases hValid with hZero | hLt
    · exact absurd hZero hNz
    · have hGeNat : (s.readU64 (state + (ABI.accDataOffset + offExpirySlot))).toNat ≤ curSlot.toNat :=
        UInt64.le_iff_toNat_le.mp hExp
      have hLtNat : curSlot.toNat < (s.readU64 (state + (ABI.accDataOffset + offExpirySlot))).toNat :=
        UInt64.lt_iff_toNat_lt.mp hLt
      omega

/-- Theorem 4 (Over-Cap Rejection): If `spent + amount > cap`, `Consume` unconditionally fails
    with unchanged state `s`. -/
theorem velonKernel_overcap_blocks_consume
    (state authority progId amount curSlot : UInt64) (s : SvmState)
    (hOver : s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount >
      s.readU64 (state + (ABI.accDataOffset + offCap))) :
    let (code, s') := SolanaM.runEntry (processConsume state authority progId amount curSlot) s
    code ≠ 0 ∧ s' = s := by
  have h := velonKernel_consume_spec state authority progId amount curSlot s
  rcases h with hFail | ⟨_, _, _, _, _, _, hLe, _⟩
  · exact hFail
  · have hLeNat := UInt64.le_iff_toNat_le.mp hLe
    have hGtNat := UInt64.lt_iff_toNat_lt.mp hOver
    omega

/-- Theorem 5 (Owner-Only Revocation & Frame Safety): `processRevoke` either fails with unchanged
    state, OR succeeds only when signed by `owner` on an active account and writes ONLY `flagRevoked`
    at `offFlags` (88). -/
theorem velonKernel_revoke_spec
    (state authority progId : UInt64) (s : SvmState) :
    let (code, s') := SolanaM.runEntry (processRevoke state authority progId) s
    (code ≠ 0 ∧ s' = s) ∨
    (code = 0 ∧
      s.readU8 (authority + ABI.accIsSignerOffset) ≠ 0 ∧
      pubkeyEqAt s (state + ABI.accDataOffset + offOwner) (authority + ABI.accKeyOffset) ∧
      s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagActive ∧
      s' = s.writeU64 (state + (ABI.accDataOffset + offFlags)) flagRevoked) := by
  unfold SolanaM.runEntry processRevoke
  unfold AccountView.isWritable AccountView.ownerPtr AccountView.dataLen AccountView.isSigner
    AccountView.dataPtr AccountView.keyPtr AccountView.readDataU64 AccountView.writeDataU64
    pubkeyEq rawLoadU8 rawLoadU64 rawStoreU64
  by_cases hw : (s.readU8 (state + ABI.accIsWritableOffset) != 0) = true
  · by_cases ho0 : (s.readU64 (state + ABI.accOwnerOffset) != s.readU64 progId) = true
    · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
        hw, ho0, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
    · by_cases ho1 : (s.readU64 (state + ABI.accOwnerOffset + 8) != s.readU64 (progId + 8)) = true
      · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
          hw, ho0, ho1, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
      · by_cases ho2 : (s.readU64 (state + ABI.accOwnerOffset + 16) != s.readU64 (progId + 16)) = true
        · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
            hw, ho0, ho1, ho2, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
        · by_cases ho3 : (s.readU64 (state + ABI.accOwnerOffset + 24) == s.readU64 (progId + 24)) = true
          · by_cases hd : (s.readU64 (state + ABI.accDataLenOffset) == stateSize) = true
            · by_cases hs : (s.readU8 (authority + ABI.accIsSignerOffset) != 0) = true
              · by_cases ha0 : (s.readU64 (state + ABI.accDataOffset + offOwner) != s.readU64 (authority + ABI.accKeyOffset)) = true
                · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                    hw, ho0, ho1, ho2, ho3, hd, hs, ha0, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                · by_cases ha1 : (s.readU64 (state + ABI.accDataOffset + offOwner + 8) != s.readU64 (authority + ABI.accKeyOffset + 8)) = true
                  · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                      hw, ho0, ho1, ho2, ho3, hd, hs, ha0, ha1, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                  · by_cases ha2 : (s.readU64 (state + ABI.accDataOffset + offOwner + 16) != s.readU64 (authority + ABI.accKeyOffset + 16)) = true
                    · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                        hw, ho0, ho1, ho2, ho3, hd, hs, ha0, ha1, ha2, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                    · by_cases ha3 : (s.readU64 (state + ABI.accDataOffset + offOwner + 24) == s.readU64 (authority + ABI.accKeyOffset + 24)) = true
                      · by_cases hf : (s.readU64 (state + (ABI.accDataOffset + offFlags)) == flagActive) = true
                        · right
                          have hsNe : s.readU8 (authority + ABI.accIsSignerOffset) ≠ 0 :=
                            bne_iff_ne.mp hs
                          have hpk : pubkeyEqAt s (state + ABI.accDataOffset + offOwner) (authority + ABI.accKeyOffset) :=
                            ⟨eq_of_not_bne ha0, eq_of_not_bne ha1, eq_of_not_bne ha2, beq_iff_eq.mp ha3⟩
                          have hfEq : s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagActive :=
                            beq_iff_eq.mp hf
                          simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require,
                            hw, ho0, ho1, ho2, ho3, hd, hs, ha0, ha1, ha2, ha3, hf,
                            Bool.false_eq_true, ↓reduceIte]
                          exact ⟨trivial, hsNe, hpk, hfEq, trivial⟩
                        · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                            hw, ho0, ho1, ho2, ho3, hd, hs, ha0, ha1, ha2, ha3, hf,
                            Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
                      · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                          hw, ho0, ho1, ho2, ho3, hd, hs, ha0, ha1, ha2, ha3,
                          Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
              · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                  hw, ho0, ho1, ho2, ho3, hd, hs, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
            · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                hw, ho0, ho1, ho2, ho3, hd, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
          · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
              hw, ho0, ho1, ho2, ho3, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
  · left; simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
      hw, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩

/-- Theorem 6 (Irreversible Revocation): A revoked account (`flags = 3`) cannot be reinitialized. -/
theorem velonKernel_revoked_blocks_reinitialize
    (state authority progId ixPtr ixLen : UInt64) (s : SvmState)
    (hRev : s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagRevoked) :
    let (code, s') := SolanaM.runEntry (processInitialize state authority progId ixPtr ixLen) s
    code ≠ 0 ∧ s' = s := by
  have hNe : ((flagRevoked == flagUninit) = false) := by decide
  unfold SolanaM.runEntry processInitialize
  unfold AccountView.isWritable AccountView.ownerPtr AccountView.dataLen AccountView.isSigner
    AccountView.readDataU64 pubkeyEq rawLoadU8 rawLoadU64
  by_cases hw : (s.readU8 (state + ABI.accIsWritableOffset) != 0) = true
  · by_cases ho0 : (s.readU64 (state + ABI.accOwnerOffset) != s.readU64 progId) = true
    · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
        hw, ho0, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
    · by_cases ho1 : (s.readU64 (state + ABI.accOwnerOffset + 8) != s.readU64 (progId + 8)) = true
      · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
          hw, ho0, ho1, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
      · by_cases ho2 : (s.readU64 (state + ABI.accOwnerOffset + 16) != s.readU64 (progId + 16)) = true
        · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
            hw, ho0, ho1, ho2, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
        · by_cases ho3 : (s.readU64 (state + ABI.accOwnerOffset + 24) == s.readU64 (progId + 24)) = true
          · by_cases hd : (s.readU64 (state + ABI.accDataLenOffset) == stateSize) = true
            · by_cases hs : (s.readU8 (authority + ABI.accIsSignerOffset) != 0) = true
              · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                  hw, ho0, ho1, ho2, ho3, hd, hs, hRev, hNe, Bool.false_eq_true, ↓reduceIte]
                exact ⟨by decide, trivial⟩
              · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                  hw, ho0, ho1, ho2, ho3, hd, hs, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
            · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
                hw, ho0, ho1, ho2, ho3, hd, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
          · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
              hw, ho0, ho1, ho2, ho3, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩
  · simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require, SolanaM.fail,
      hw, Bool.false_eq_true, ↓reduceIte]; exact ⟨by decide, trivial⟩

/-- Theorem 7 (Constructive Liveness for Consume): A valid active unexpired within-cap `Consume`
    succeeds with `code = 0` and stores `spent + amount`. -/
theorem velonKernel_consume_live
    (state authority progId amount curSlot : UInt64) (s : SvmState)
    (hw : s.readU8 (state + ABI.accIsWritableOffset) ≠ 0)
    (hown : pubkeyEqAt s (state + ABI.accOwnerOffset) progId)
    (hd : s.readU64 (state + ABI.accDataLenOffset) = stateSize)
    (hs : s.readU8 (authority + ABI.accIsSignerOffset) ≠ 0)
    (hdel : pubkeyEqAt s (state + ABI.accDataOffset + offDelegate) (authority + ABI.accKeyOffset))
    (hact : s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagActive)
    (hexp : s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) = 0 ∨
      curSlot < s.readU64 (state + (ABI.accDataOffset + offExpirySlot)))
    (hnoovf : s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount ≥
      s.readU64 (state + (ABI.accDataOffset + offSpent)))
    (hcap : s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount ≤
      s.readU64 (state + (ABI.accDataOffset + offCap))) :
    let (code, s') := SolanaM.runEntry (processConsume state authority progId amount curSlot) s
    code = 0 ∧
      s'.readU64 (state + (ABI.accDataOffset + offSpent)) =
        s.readU64 (state + (ABI.accDataOffset + offSpent)) + amount := by
  have hexpBool : ((s.readU64 (state + (ABI.accDataOffset + offExpirySlot)) == 0) ||
      decide (curSlot < s.readU64 (state + (ABI.accDataOffset + offExpirySlot)))) = true := by
    rcases hexp with hz | hlt
    · simp [hz]
    · simp [hlt]
  obtain ⟨ho0, ho1, ho2, ho3⟩ := hown
  obtain ⟨hd0, hd1, hd2, hd3⟩ := hdel
  unfold SolanaM.runEntry processConsume
  unfold AccountView.isWritable AccountView.ownerPtr AccountView.dataLen AccountView.isSigner
    AccountView.dataPtr AccountView.keyPtr AccountView.readDataU64 AccountView.writeDataU64
    pubkeyEq checkedAdd64 rawLoadU8 rawLoadU64 rawStoreU64
  simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require,
    hw, ho0, ho1, ho2, ho3, hd, hs, hd0, hd1, hd2, hd3, hact, hexpBool, hnoovf, hcap,
    beq_self_eq_true, bne_iff_ne, ne_eq, not_true_eq_false, not_false_eq_true,
    decide_true, ↓reduceIte, SvmState.readU64_writeU64_same, and_self]

/-- Theorem 8 (Constructive Liveness for Revoke): A valid owner-signed `Revoke` on an active
    account succeeds with `code = 0` and sets `flags = flagRevoked` (3). -/
theorem velonKernel_revoke_live
    (state authority progId : UInt64) (s : SvmState)
    (hw : s.readU8 (state + ABI.accIsWritableOffset) ≠ 0)
    (hown : pubkeyEqAt s (state + ABI.accOwnerOffset) progId)
    (hd : s.readU64 (state + ABI.accDataLenOffset) = stateSize)
    (hs : s.readU8 (authority + ABI.accIsSignerOffset) ≠ 0)
    (hauth : pubkeyEqAt s (state + ABI.accDataOffset + offOwner) (authority + ABI.accKeyOffset))
    (hact : s.readU64 (state + (ABI.accDataOffset + offFlags)) = flagActive) :
    let (code, s') := SolanaM.runEntry (processRevoke state authority progId) s
    code = 0 ∧ s'.readU64 (state + (ABI.accDataOffset + offFlags)) = flagRevoked := by
  obtain ⟨ho0, ho1, ho2, ho3⟩ := hown
  obtain ⟨ha0, ha1, ha2, ha3⟩ := hauth
  unfold SolanaM.runEntry processRevoke
  unfold AccountView.isWritable AccountView.ownerPtr AccountView.dataLen AccountView.isSigner
    AccountView.dataPtr AccountView.keyPtr AccountView.readDataU64 AccountView.writeDataU64
    pubkeyEq rawLoadU8 rawLoadU64 rawStoreU64
  simp only [Bind.bind, Pure.pure, SolanaM.bind, SolanaM.pure, SolanaM.require,
    hw, ho0, ho1, ho2, ho3, hd, hs, ha0, ha1, ha2, ha3, hact,
    beq_self_eq_true, bne_iff_ne, ne_eq, not_true_eq_false, not_false_eq_true,
    ↓reduceIte, SvmState.readU64_writeU64_same, and_self]

open Lean Elab Command in
#eval show CommandElabM Unit from
  liftTermElabM (LeanSVM.Verify.Hygiene.auditNamespace "Examples.VelonSpendingKernel.")

end Examples.VelonSpendingKernel
