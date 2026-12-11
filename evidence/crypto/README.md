# Crypto compatibility fixture

`canonical-digest-fixture.json` records the clean-install canonical identities and
cryptographic outputs exercised by `native/myrmeon-core/tests/crypto_compat.rs`. The
tests independently check published SHA-256, HMAC and PBKDF2 known answers. The journal
records used for replay are synthetic.

The fixture is committed so the test is reproducible offline. The test can regenerate a
`current-digest-fixture.json` capture when run with `--ignored`; that generated file is
not committed.
