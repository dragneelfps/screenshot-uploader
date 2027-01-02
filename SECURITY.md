# Security Policy

## Supported versions

Screenshot Uploader is pre-1.0 software. Security fixes are provided for the latest published release on the `main` branch only.

| Version | Supported |
| --- | --- |
| Latest published `v0.x` release | Yes |
| Older releases | No |

## Reporting a vulnerability

Do not open a public GitHub issue with exploit details, credentials, tokens, or private screenshot contents.

Report vulnerabilities privately through GitHub private vulnerability reporting:

<https://github.com/dragneelfps/screenshot-uploader/security/advisories/new>

Please include:

- A description of the issue and its impact.
- Steps to reproduce or a proof of concept, if available.
- Affected version or commit.
- Any suggested mitigation.

Use redacted or synthetic data in reports. Never include real Google OAuth client secrets, refresh tokens, personal screenshots, email addresses, or local paths.

The bundled Google OAuth desktop client ID and client secret are compile-time application credentials that are extractable from any desktop binary; they are not treated as server-side secrets. Reports are still welcome if a credential is abused, a release binary contains unintended data, or a vulnerability affects users' accounts, local files, or the Google Drive integration.
