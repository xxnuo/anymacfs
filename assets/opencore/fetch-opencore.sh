#!/bin/sh
set -eu

# Downloads open-source OpenCore EFI, minimal Recovery kexts, ACPI SSDT, and macserial.linux
# into <dest_dir> (default: /usr/local/share/anymacfs/opencore).
# Zero Apple proprietary files are downloaded or included.

DEST_DIR="${1:-/usr/local/share/anymacfs/opencore}"

OPENCORE_VERSION="${OPENCORE_VERSION:-1.0.7}"
LILU_VERSION="${LILU_VERSION:-1.7.2}"
VIRTUALSMC_VERSION="${VIRTUALSMC_VERSION:-1.3.8}"
VMHIDE_VERSION="${VMHIDE_VERSION:-2.0.0}"
CRYPTEXFIXUP_VERSION="${CRYPTEXFIXUP_VERSION:-1.0.5}"

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)"
TMP_BASE="${ANYMACFS_TMP_DIR:-$REPO_ROOT/.tmp}"
mkdir -p "$TMP_BASE"
WORK_DIR="$(mktemp -d "$TMP_BASE/fetch-opencore.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

fetch() {
  url="$1"
  out="$2"
  echo "[fetch-opencore] downloading $url" >&2
  curl -fsSL --retry 3 --retry-delay 2 --connect-timeout 20 --max-time 180 "$url" -o "$out"
}

mkdir -p \
  "$DEST_DIR/EFI/BOOT" \
  "$DEST_DIR/EFI/OC/ACPI" \
  "$DEST_DIR/EFI/OC/Drivers" \
  "$DEST_DIR/EFI/OC/Kexts" \
  "$DEST_DIR/EFI/OC/Resources" \
  "$DEST_DIR/EFI/OC/Tools"

# 1. OpenCorePkg RELEASE
OC_ZIP="$WORK_DIR/opencore.zip"
fetch "https://github.com/acidanthera/OpenCorePkg/releases/download/${OPENCORE_VERSION}/OpenCore-${OPENCORE_VERSION}-RELEASE.zip" "$OC_ZIP"

unzip -q -j "$OC_ZIP" "X64/EFI/BOOT/BOOTx64.efi" -d "$DEST_DIR/EFI/BOOT"
unzip -q -j "$OC_ZIP" "X64/EFI/OC/OpenCore.efi" -d "$DEST_DIR/EFI/OC"
unzip -q -j "$OC_ZIP" \
  "X64/EFI/OC/Drivers/OpenRuntime.efi" \
  "X64/EFI/OC/Drivers/OpenHfsPlus.efi" \
  "X64/EFI/OC/Drivers/ResetNvramEntry.efi" \
  -d "$DEST_DIR/EFI/OC/Drivers"
unzip -q -j "$OC_ZIP" "Docs/AcpiSamples/Binaries/SSDT-EC-USBX.aml" -d "$DEST_DIR/EFI/OC/ACPI"
unzip -q -j "$OC_ZIP" "Utilities/macserial/macserial.linux" -d "$DEST_DIR"
chmod 0755 "$DEST_DIR/macserial.linux"

# 2. Lilu.kext
LILU_ZIP="$WORK_DIR/lilu.zip"
fetch "https://github.com/acidanthera/Lilu/releases/download/${LILU_VERSION}/Lilu-${LILU_VERSION}-RELEASE.zip" "$LILU_ZIP"
unzip -q "$LILU_ZIP" "Lilu.kext/*" -d "$DEST_DIR/EFI/OC/Kexts"

# 3. VirtualSMC.kext
VSMC_ZIP="$WORK_DIR/virtualsmc.zip"
fetch "https://github.com/acidanthera/VirtualSMC/releases/download/${VIRTUALSMC_VERSION}/VirtualSMC-${VIRTUALSMC_VERSION}-RELEASE.zip" "$VSMC_ZIP"
mkdir -p "$WORK_DIR/vsmc"
unzip -q "$VSMC_ZIP" "Kexts/VirtualSMC.kext/*" -d "$WORK_DIR/vsmc"
rm -rf "$DEST_DIR/EFI/OC/Kexts/VirtualSMC.kext"
cp -a "$WORK_DIR/vsmc/Kexts/VirtualSMC.kext" "$DEST_DIR/EFI/OC/Kexts/"

# 4. VMHide.kext
VMH_ZIP="$WORK_DIR/vmhide.zip"
fetch "https://github.com/Carnations-Botanica/VMHide/releases/download/${VMHIDE_VERSION}/VMHide-${VMHIDE_VERSION}-RELEASE.zip" "$VMH_ZIP"
unzip -q "$VMH_ZIP" "VMHide.kext/*" -d "$DEST_DIR/EFI/OC/Kexts"

# 5. CryptexFixup.kext
CRYPTEX_ZIP="$WORK_DIR/cryptexfixup.zip"
fetch "https://github.com/acidanthera/CryptexFixup/releases/download/${CRYPTEXFIXUP_VERSION}/CryptexFixup-${CRYPTEXFIXUP_VERSION}-RELEASE.zip" "$CRYPTEX_ZIP"
unzip -q "$CRYPTEX_ZIP" "CryptexFixup.kext/*" -d "$DEST_DIR/EFI/OC/Kexts"

# 6. AppleMCEReporterDisabler.kext (codeless Info.plist kext)
MCE_ZIP="$WORK_DIR/mce.zip"
fetch "https://github.com/acidanthera/bugtracker/files/3703498/AppleMCEReporterDisabler.kext.zip" "$MCE_ZIP"
unzip -q "$MCE_ZIP" "AppleMCEReporterDisabler.kext/*" -d "$DEST_DIR/EFI/OC/Kexts"

# Copy config template if present alongside this script
if [ -f "$SCRIPT_DIR/config.plist.tmpl" ]; then
  cp -f "$SCRIPT_DIR/config.plist.tmpl" "$DEST_DIR/config.plist.tmpl"
fi

printf '%s\n' "$OPENCORE_VERSION" > "$DEST_DIR/opencore.version"

# Verify required artifacts exist and are non-empty
for req in \
  "$DEST_DIR/EFI/BOOT/BOOTx64.efi" \
  "$DEST_DIR/EFI/OC/OpenCore.efi" \
  "$DEST_DIR/EFI/OC/Drivers/OpenRuntime.efi" \
  "$DEST_DIR/EFI/OC/Drivers/OpenHfsPlus.efi" \
  "$DEST_DIR/EFI/OC/Drivers/ResetNvramEntry.efi" \
  "$DEST_DIR/EFI/OC/ACPI/SSDT-EC-USBX.aml" \
  "$DEST_DIR/EFI/OC/Kexts/Lilu.kext/Contents/MacOS/Lilu" \
  "$DEST_DIR/EFI/OC/Kexts/VirtualSMC.kext/Contents/MacOS/VirtualSMC" \
  "$DEST_DIR/EFI/OC/Kexts/VMHide.kext/Contents/MacOS/VMHide" \
  "$DEST_DIR/EFI/OC/Kexts/CryptexFixup.kext/Contents/MacOS/CryptexFixup" \
  "$DEST_DIR/EFI/OC/Kexts/AppleMCEReporterDisabler.kext/Contents/Info.plist" \
  "$DEST_DIR/macserial.linux"; do
  if [ ! -s "$req" ]; then
    echo "[fetch-opencore] ERROR: missing required file: $req" >&2
    exit 1
  fi
done

echo "[fetch-opencore] installed OpenCore ${OPENCORE_VERSION} + kexts to $DEST_DIR" >&2
