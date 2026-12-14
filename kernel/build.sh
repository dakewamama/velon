#!/usr/bin/env bash
set -euo pipefail

# Reproducible certified sBPF v3 build for VelonSpendingKernel using aeyakovenko/lean-svm.
# Requires Lean 4.36.0 (`leanprover/lean4:v4.36.0`) and a checkout of `lean-svm`.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LEAN_SVM_DIR="${LEAN_SVM_DIR:-/tmp/lean-svm}"
LEAN_SVM_COMMIT="50180d6b98071e28229459168109110a9677f957"

if [ ! -d "$LEAN_SVM_DIR" ]; then
  echo "error: LEAN_SVM_DIR ($LEAN_SVM_DIR) does not exist." >&2
  echo "Clone https://github.com/aeyakovenko/lean-svm at $LEAN_SVM_COMMIT first." >&2
  exit 1
fi

ACTUAL_COMMIT="$(git -C "$LEAN_SVM_DIR" rev-parse HEAD)"
cp "$SCRIPT_DIR/VelonSpendingKernel.lean" "$LEAN_SVM_DIR/Examples/VelonSpendingKernel.lean"

pushd "$LEAN_SVM_DIR" >/dev/null
lake build Examples.VelonSpendingKernel LeanSVM.Compiler.CertifyBase LeanSVM.Compiler.CertificateCanonical LeanSVM.Compiler.CertificateSHA256
LEAN_PATH="$LEAN_SVM_DIR/.lake/build/lib/lean" lean --run "$SCRIPT_DIR/CertifyBuild.lean" \
  "$SCRIPT_DIR/artifacts/velon_spending_kernel.so" \
  "$SCRIPT_DIR/artifacts/velon_spending_kernel.cert.json" \
  "$SCRIPT_DIR/VelonSpendingKernel.lean" \
  "$ACTUAL_COMMIT"
popd >/dev/null
