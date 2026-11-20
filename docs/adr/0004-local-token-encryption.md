# Encrypt channel tokens with a local key

Spout encrypts channel tokens and stores them in local SQLite by channel ID. On first use, it generates a random key and stores it in a separate local file readable only by the current OS user. Foreground and background processes load the key automatically without prompting for a password.

This protects tokens if the database file alone is disclosed. Anyone who obtains both the database and the key can decrypt the tokens. File access permissions and unattended unlocking must be verified on Linux, macOS, and Windows.
