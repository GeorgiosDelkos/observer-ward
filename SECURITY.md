# Security

Observer Ward is a local macOS menu-bar app. It stores:

- Non-secret config in `~/Library/Application Support/observer-ward/config.json` (cluster names, kubeconfig *paths*, SSH host/user/key *paths*)
- The Grafana service-account token in the macOS Keychain (never in `config.json`)

SSH private keys and kubeconfig files stay where you pointed the app; they are not copied into the config directory.

## Post-quantum cryptography

Recorded traffic could be decrypted later by a quantum computer, so key exchange matters first. What the app does today:

| Channel | Key exchange | Authentication |
|---|---|---|
| SSH hosts | `mlkem768x25519-sha256` first, classical if the server has no ML-KEM | Host and user keys as configured, usually Ed25519, ECDSA or RSA |
| Kubernetes API, Grafana | `X25519MLKEM768` first on TLS 1.3, classical if the server lacks it | Certificates of the server, classical today |
| Updates | The bundle is public, so confidentiality does not matter | minisign (Ed25519), the only scheme the Tauri updater supports |

A classical fallback is allowed, so that older servers keep working. For SSH it is logged as a warning. OpenSSH offers ML-KEM from 9.9; versions 9.0 to 9.8 only have `sntrup761`, which the app does not offer because the Rust implementation is still a release candidate.

Classical signatures are only at risk once a large quantum computer exists, as they cannot be forged retroactively. They will need replacing before then.

## Reporting a vulnerability

Please use [GitHub private vulnerability reporting](https://github.com/GeorgiosDelkos/observer-ward/security/advisories/new) on this repository.

Do not open a public issue for a security report.

## Supported versions

Only the current `main` branch (and any tagged release cut from it) is supported.
