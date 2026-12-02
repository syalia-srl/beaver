# Automatic-event cold path, 2026-12-01

Parent `a2ecd14` against head `a94ef02`, three alternating rounds of 100
operations with a fixed 256 KiB payload. Each side ran in its own installed
environment. The payload SHA-256 is the same on both sides; every raw run
file is hashed in the JSON. The host is a shared GitHub runner, so these are
short comparative trials, not capacity claims.

| case | parent ops/s | head ops/s | head ÷ parent |
|---|---:|---:|---:|
| `dict_set_cold` | 327.4 | 309.8 | 0.946 |
| `log_log_cold` | 320.3 | 353.6 | 1.104 |
| `channel_publish_cold` | 308.7 | 365.1 | 1.183 |

Hashes:

- head wheel: `1035c2eda32f517bc8fb0d082d4e7093a0105e42d471c89f6721cc3fd85a9697` (`a94ef021282fc2d586fae82ffc6c54cb3fffe597`)
- parent wheel: `113c77b6805617b9aca10bfb6fb468bdf32fb01dc437e1492fdd0c3931a4a27d` (`a2ecd141087451bf16b76a5bde30d971efde3b13`)
- payload: `d509bff642a353f88582e8a846ecae041c333b79c57a7a24ff310fbdb7e914e9`

The benchmark ran on `a94ef02`; `47e672e` changes only a test call signature.

`dict_set_cold` stores the large value but its event metadata is only the
key, so it is neutral within run-to-run noise (another run measured 1.011×).
`log_log_cold` and `channel_publish_cold` carry the whole value in the
released event payload; the head stops parsing it when nobody opened the
bus, which is the measured gain.

Reproduce through the opt-in lane:

```bash
gh workflow run core-coverage.yml --ref <branch> \
  -f lanes=wheel -f benchmark=true \
  -f parent_sha=a2ecd141087451bf16b76a5bde30d971efde3b13
```
