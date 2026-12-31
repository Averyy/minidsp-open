# MiniDSP's parameter files for current models

The `DSP_default_parameters.xml` files from which the build makes the default presets for
a [preset reset](../../../docs/ref-device-state-recovery.md#reset-to-defaults). They are
also the source of the [address tables](../../../docs/ref-address-tables.md). Read this
before you add or replace one.

## Provenance and rights

The `*/DSP_default_parameters.xml` files are MiniDSP Device Console app
resources, extracted from
`Contents/Resources/device_support_package/DSP_Structures/`. They are included
for interoperability: interpreting device registers and generating default
preset/reset payloads. MiniDSP retains its rights in these files. They and their
generated vendor-data descendants are excluded from this repository's MIT
license; this notice does not grant a separate redistribution license.

See the root [NOTICE](../../../NOTICE) for vendor-data scope and attribution to
minidsp-rs (protocol knowledge and the separate legacy SigmaStudio export
corpus, Apache-2.0). Its [license](../../../third_party/licenses/minidsp-rs-Apache-2.0.txt)
does not relicense MiniDSP's underlying resources. Preserve these provenance
notices when refreshing or distributing the assets and generated payloads.

Normal desktop and ESP32 builds must depend only on the files in this tree, not
on the private reverse-engineered `app/Audio Firmware/` extraction tree.

## Contents

One directory for each DSP ID: `99` from Device Console 1.2.6-beta.5, and `100`, `101`,
`105`, `110`, `111`, `113` and `115` from 1.2.3. In 1.2.6-beta.5 those hold the same
addresses and values; only channel labels of `115` differ.

MiniDSP's file for `110` has an error: it gives the level meters `Meter_5_0` and
`Meter_5_1` the addresses 4390 and 4391, which belong to the filter `PEQ_4_1`. The build
writes the filters after the single values, so the filter's own defaults win.

## Use

`protocol/build.rs` parses the files at build time and puts compact default presets into
`OUT_DIR`. The desktop program and the firmware contain those and never read the XML.

## Update

1. Compare a newer Device Console, unpacked in `APP_DIR`, with the supported models. This also updates the [coverage page](../../../docs/ref-device-coverage.md):

   ```bash
   uv run python tools/extract_device_support_matrix.py APP_DIR
   ```

2. Copy the changed `DSP_default_parameters.xml` files into this directory and build again.
