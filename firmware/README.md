# Embedded OVMF

The x86-64 non-Secure-Boot OVMF code, its matching variable template, and the license notices come from [QEMU v9.0.0 pc-bios](https://github.com/qemu/qemu/tree/v9.0.0/pc-bios). The firmware data is embedded without modification after decompressing the upstream `.bz2` files.

| File | SHA-256 |
| --- | --- |
| `edk2-x86_64-code.fd` | `2df617a6fd1bae41ec7c0e3bceca96c928a5a88d8dc198468d34733393ab2792` |
| `edk2-i386-vars.fd` | `5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e` |
| `edk2-licenses.txt` | `1ddeaed2e7d2e9ecb960bdfc1b8ee45387aff70d056d985d145949af3951657c` |

The firmware notices are also available with `remu ovmf-license`.

## ARM64 EDK II

The ARM64 code image and variable template use the same upstream QEMU v9.0.0
`pc-bios` release and the accompanying `edk2-licenses.txt`. The upstream
`edk2-aarch64-code.fd.bz2` and `edk2-arm-vars.fd.bz2` files are decompressed
and gzip-compressed for embedding. Each decompressed flash image is 64 MiB.
The remu ARM64 KVM board runs the EDK II firmware directly.

| Embedded file | SHA-256 (gzip) |
| --- | --- |
| `edk2-aarch64-code.fd.gz` | `ef3bf614025f8fa67fc9e59c16def2f5bd381e6a668c3a1fcbc5d9092cd35340` |
| `edk2-arm-vars.fd.gz` | `22fe4e98380fb56a773d3234dea0dbe16c5557745d2a2a81dd595496e1a26a78` |
