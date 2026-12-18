const MASK: &[u8] = b"omniroute-public-v1";

pub(crate) enum PublicCred {
    CodexId,
    AntigravityId,
    AntigravitySecret,
}

impl PublicCred {
    pub(crate) fn resolve_public_cred(self) -> String {
        let (key, bytes): (&str, &[u8]) = match self {
            Self::CodexId => (
                "CODEX_OAUTH_CLIENT_ID",
                &[
                    14, 29, 30, 54, 55, 34, 26, 21, 8, 104, 53, 47, 85, 95, 15, 83, 110, 29, 105,
                    14, 53, 30, 94, 26, 29, 20, 26, 11,
                ],
            ),
            Self::AntigravityId => (
                "ANTIGRAVITY_OAUTH_CLIENT_ID",
                &[
                    94, 93, 89, 88, 66, 95, 67, 68, 83, 29, 69, 76, 83, 65, 29, 14, 69, 5, 66, 6,
                    3, 92, 1, 64, 94, 25, 23, 23, 72, 66, 70, 87, 26, 29, 12, 65, 25, 91, 7, 89, 9,
                    93, 66, 92, 16, 4, 75, 76, 0, 5, 17, 66, 14, 12, 66, 17, 93, 10, 24, 29, 12, 0,
                    12, 26, 26, 17, 72, 30, 1, 76, 15, 6, 14,
                ],
            ),
            Self::AntigravitySecret => (
                "ANTIGRAVITY_OAUTH_CLIENT_SECRET",
                &[
                    40, 34, 45, 58, 34, 55, 88, 63, 80, 21, 54, 34, 48, 88, 81, 85, 97, 18, 125,
                    37, 92, 3, 37, 48, 87, 6, 44, 38, 25, 10, 67, 19, 40, 40, 5,
                ],
            ),
        };
        std::env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                bytes
                    .iter()
                    .zip(MASK.iter().cycle())
                    .map(|(b, m)| char::from(b ^ m))
                    .collect()
            })
    }
}
