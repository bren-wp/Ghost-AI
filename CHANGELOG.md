# Ghost AI by Brendigo — release history

## v0.1.6 — Recovery foundation and bounded network responses

- Bound direct HTTP response bodies and reject oversized streams before processing.
- Make the v12-to-v13 SQLite migration transactional and refuse to drop populated legacy tables.
- Verify encrypted sync snapshots before publication, including SQLite integrity and ciphertext read-back.
- Introduce an independent encrypted database recovery catalog, immutable authenticated manifests, OS-protected anchors and exclusive recovery leases.
- Capture both canonical and device-local SQLite images separately, with bounded-memory streaming encryption and verified isolated restore staging.
- Add an offline Unix replacement and rollback executor, authenticated completion receipts, and startup reconciliation before database initialization.
- Add daily-at-startup database backup for explicitly provisioned catalogs; missing required catalogs fail closed.
- Add a Windows NTFS native replacement candidate and isolated regression coverage. Windows live activation remains disabled pending physical durability and ACL acceptance.
- Extend managed startup generations with an encrypted, authenticated inventory of attachments, file history, application-owned skills, skill trash and selected configuration, including a consistent permission-grants SQLite snapshot.
- This candidate does not yet include continuous online backup, full application file coverage, restoration of auxiliary files, portable recovery keys or verified Windows power-loss recovery. Release publication remains subject to all mandatory exact-SHA gates.

## v0.1.5 — Release recovery and credential cache hardening

- Bound the OS credential cache to 256 entries and five-minute freshness, with zeroization on eviction and a per-entry byte cap.
- Reject unsafe public-to-private and HTTPS-downgrade HTTP redirects in the direct fetch client; browser and DNS enforcement remain separate.
- Validate MCP argument shape, nesting and text size before scanning.
- Validate actual Office archive decompression and reject traversal paths.
- Refuse to migrate a database created by a newer schema version.

- Zeroize cached fallback API credentials when removed or replaced; caller-owned copies remain a separate audit concern.
- Open SQLite files using literal filesystem paths instead of interpolated URI strings.
- Enforce backend attachment size limits before base64 decoding and after decoding; full MIME/container validation remains separate.

- Run mandatory Quality Gates on versioned release branches and require the exact tested commit before publication.
- Serialize release publication, prevent tag-triggered duplicate builds and reject a moved release branch or mismatched tag.
- Verify synchronized JavaScript, Tauri and Rust package versions, including the root Cargo.lock entry.
- Keep verified manual packages eligible for stable distribution without platform certificates; automatic updates still require trusted cryptographic signing.
- Include the merged credential-cache coherence, rotation and production-keychain regression changes.
- Verify uploaded asset sizes and SHA-256 digests before public stable release; resume identical partial uploads without overwriting published versions.

## v0.1.4 — Provider workspace and connection reliability

- Redesigned provider settings with searchable cloud/local/custom navigation, responsive model cards and consistent Ghost AI dialogs.
- Aligned 43 built-in provider routes and discovery capabilities, including ZenMux, Z.ai and Tencent TokenHub.
- Expanded OpenAI discovery to reasoning and fine-tuned conversation models.
- Normalized Ollama native and OpenAI-compatible URLs across discovery and conversation.
- Added optional credentials for protected LM Studio, GPUStack and OVMS servers and model-specific connection testing.
- Normalized API keys on save as well as discovery and connection checks; reject duplicate or empty active model IDs before mutation.
- Fixed hidden model filters when a configured list shrinks and reset filters when changing providers.
- Preserved safe provider errors, regression coverage, compatible dependency updates and independent security scans. Routine Dependabot version PRs are disabled.
- Release packages are published only after matching source, platform builds and mandatory quality gates pass. Cloud account-specific live model availability is not guaranteed.

## v0.1.3 — CI hardening and dependency consolidation

- Consolidates pending dependency upgrades, reverting incompatible rand/rig API bumps until full migration is available.
- Hardens MCP OAuth server discovery against issuer mismatches and remote HTTP, and bounds untrusted WebView HTML delivery size/queue.
- Adds full static frontend/Rust dead-code candidate reports and first-party security review coverage.
- Distributes Windows Setup/Portable/Update, Linux DEB/AppImage and macOS DMG/portable app ZIP after passing required cross-platform tests.
- Consolidates pending dependency upgrades into one auditable change set; compatibility must be confirmed by the final CI runs.
- Restores frozen pnpm/Cargo lockfile consistency and retains audited package overrides.
- Runs quality checks on merged `main`, executes all Windows Rust library tests and requires complete viewport screenshot evidence.
- Strengthens release blocking tests for JavaScript and Rust dependency security findings.
- Requires actual build, startup, installer, update and packaging evidence before release. The published v0.1.3 remains a preview; see its release assets and verification results.

## v0.1.2 — Windows launch and recovery

- Prevents the updater component from initializing before the required trusted updater key is available, addressing the confirmed Windows launch regression in v0.1.1.
- Keeps automatic software updates disabled unless the signed update channel is correctly provisioned.
- Captures an early startup failure report locally to help diagnose initialization and data-storage errors.
- Displays helpful failure messages in the portable launcher and installed-app updater instead of terminating silently.
- Requires Windows release builds to pass actual startup, installation and updater checks before publication.
- Adds repeatable diagnostics and preserves the user’s existing application data during troubleshooting.

Windows, Linux and macOS packages should be regarded as verified **only after** their matching build and startup checks pass. New releases do not remove the need for operating-system signing and notarization where applicable.

## v0.1.1 — initial unified distribution

- Introduced the Ghost AI by Brendigo visual identity, first-run license terms, responsive interface, packaged application builds and optional signed update infrastructure.
- A Windows startup regression was discovered after publication. Do not treat this release as a known-good Windows build.
