# Embedded OVMF

The x86-64 non-Secure-Boot OVMF code, its matching variable template, and the license notices come from [QEMU v9.0.0 pc-bios](https://github.com/qemu/qemu/tree/v9.0.0/pc-bios). The firmware data is embedded without modification after decompressing the upstream `.bz2` files.

| File | SHA-256 |
| --- | --- |
| `edk2-x86_64-code.fd` | `2df617a6fd1bae41ec7c0e3bceca96c928a5a88d8dc198468d34733393ab2792` |
| `edk2-i386-vars.fd` | `5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e` |
| `edk2-licenses.txt` | `1ddeaed2e7d2e9ecb960bdfc1b8ee45387aff70d056d985d145949af3951657c` |

The firmware notices are also available with `remu ovmf-license`.
