// SPDX-License-Identifier: AGPL-3.0-or-later

//! Startup validation for `CLIENT_IP_HEADER`.

use std::process::Command;

const TEST_ENCRYPTION_KEY: &str = "dGVzdC1hZXMta2V5LWZvci11bml0LXRlc3RzISEhISE=";

#[test]
fn invalid_client_ip_header_stops_startup_before_any_database_work() {
    for (case, value) in [
        ("invalid name", "not a header"),
        ("invalid token", "bad:header"),
        ("empty", ""),
    ] {
        let dir = std::env::temp_dir().join(format!(
            "trakkt-client-ip-startup-{}-{}",
            case.replace(' ', "-"),
            uuid::Uuid::new_v4()
        ));
        let database_path = dir.join("missing-parent").join("trakkt.sqlite");
        let database_url = format!("sqlite://{}", database_path.display());

        let output = Command::new(env!("CARGO_BIN_EXE_trakkt"))
            .env("TRAKKT_MODE", "personal")
            .env("DATABASE_URL", &database_url)
            .env("JWT_SECRET_KEY", "test-jwt-secret-not-for-production")
            .env("ENCRYPTION_KEY", TEST_ENCRYPTION_KEY)
            .env("CLIENT_IP_HEADER", value)
            .output()
            .expect("run the server binary");

        assert!(!output.status.success(), "{case}: server must not start");
        let stderr = String::from_utf8(output.stderr).expect("UTF-8 startup stderr");
        assert!(stderr.contains("CLIENT_IP_HEADER"), "{case}: {stderr}");
        assert!(stderr.contains(&format!("{value:?}")), "{case}: {stderr}");
        assert!(
            stderr.contains("valid HTTP header name"),
            "{case}: {stderr}"
        );
        assert!(
            !stderr.contains("failed to connect to database"),
            "{case}: startup reached the database: {stderr}"
        );
        assert!(
            !database_path.exists(),
            "{case}: startup created a database file"
        );
        assert!(
            !dir.exists(),
            "{case}: startup created the database directory"
        );
    }
}
