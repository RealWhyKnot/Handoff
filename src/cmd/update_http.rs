use std::time::Duration;

use crate::update_state::is_loopback_url;
use crate::util;

pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
pub const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_IDLE: Duration = Duration::from_secs(30);
const MAX_UPDATE_REDIRECTS: usize = 5;
const TRUSTED_GITHUB_CDN_HOSTS: [&str; 3] = [
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

fn is_trusted_github_redirect(next: &url::Url) -> bool {
    if next.port_or_known_default() != Some(443) {
        return false;
    }
    let Some(host) = next.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("github.com") {
        return next.path().starts_with("/RealWhyKnot/Handoff/releases/");
    }
    TRUSTED_GITHUB_CDN_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

pub(super) fn check_update_redirect(
    initial: &url::Url,
    next: &url::Url,
    hops: usize,
) -> Result<(), String> {
    if hops >= MAX_UPDATE_REDIRECTS {
        return Err("too many redirects".to_owned());
    }
    if !next.username().is_empty() || next.password().is_some() {
        return Err("redirect URL contains credentials".to_owned());
    }
    let Some(initial_host) = initial.host_str() else {
        return Err("redirect missing initial host".to_owned());
    };
    let Some(next_host) = next.host_str() else {
        return Err("redirect missing destination host".to_owned());
    };
    match (initial.scheme(), next.scheme()) {
        ("https", "https") => {
            if (next_host.eq_ignore_ascii_case(initial_host)
                && next.port_or_known_default() == initial.port_or_known_default())
                || is_trusted_github_redirect(next)
            {
                Ok(())
            } else {
                Err(format!("disallowed redirect host {next_host}"))
            }
        }
        ("https", other) => Err(format!("disallowed redirect scheme downgrade to {other}")),
        ("http", "http")
            if is_loopback_url(initial)
                && is_loopback_url(next)
                && next_host.eq_ignore_ascii_case(initial_host)
                && next.port_or_known_default() == initial.port_or_known_default() =>
        {
            Ok(())
        }
        ("http", "https") if is_loopback_url(initial) && is_trusted_github_redirect(next) => Ok(()),
        (_, other) => Err(format!("disallowed redirect to {other}://{next_host}")),
    }
}

pub(super) fn update_client() -> Result<reqwest::Client, String> {
    util::install_crypto_provider();
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        let Some(initial) = attempt.previous().first() else {
            return attempt.error(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "redirect missing initial URL",
            ));
        };
        match check_update_redirect(initial, attempt.url(), attempt.previous().len()) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                reason,
            )),
        }
    });
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_IDLE)
        .redirect(policy)
        .user_agent(format!("Handoff/{}", crate::VERSION))
        .build()
        .map_err(|err| format!("build the HTTP client: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> url::Url {
        url::Url::parse(raw).unwrap()
    }

    #[test]
    fn allows_legitimate_relay_and_github_release_redirects() {
        let relay = parsed("https://handoff.whyknot.dev/dl/handoff.exe");
        let gh_latest =
            parsed("https://github.com/RealWhyKnot/Handoff/releases/latest/download/handoff.exe");
        let cdn = parsed("https://objects.githubusercontent.com/github-production-release-asset/x");
        let release_assets = parsed("https://release-assets.githubusercontent.com/a/b");

        assert!(check_update_redirect(&relay, &gh_latest, 1).is_ok());
        assert!(check_update_redirect(&relay, &cdn, 2).is_ok());
        assert!(check_update_redirect(&gh_latest, &release_assets, 1).is_ok());
        assert!(
            check_update_redirect(&relay, &parsed("https://handoff.whyknot.dev/dl/v2"), 1).is_ok()
        );
    }

    #[test]
    fn rejects_downgrade_untrusted_hosts_foreign_repos_and_excess_hops() {
        let relay = parsed("https://handoff.whyknot.dev/dl/handoff.exe");
        assert!(
            check_update_redirect(
                &relay,
                &parsed("http://handoff.whyknot.dev/dl/handoff.exe"),
                1
            )
            .is_err()
        );
        assert!(
            check_update_redirect(&relay, &parsed("https://evil.example/handoff.exe"), 1).is_err()
        );
        assert!(
            check_update_redirect(
                &relay,
                &parsed("https://github.com/OtherOrg/OtherRepo/releases/download/v1/handoff.exe"),
                1,
            )
            .is_err()
        );
        assert!(
            check_update_redirect(&relay, &parsed("https://127.0.0.1/handoff.exe"), 1).is_err()
        );
        assert!(
            check_update_redirect(
                &relay,
                &parsed("https://handoff.whyknot.dev:8443/dl/handoff.exe"),
                1,
            )
            .is_err()
        );
        assert!(
            check_update_redirect(
                &relay,
                &parsed(
                    "https://github.com:8443/RealWhyKnot/Handoff/releases/download/v1/handoff.exe"
                ),
                1,
            )
            .is_err()
        );
        assert!(
            check_update_redirect(
                &relay,
                &parsed("https://user:pass@handoff.whyknot.dev/dl/handoff.exe"),
                1,
            )
            .is_err()
        );
        assert!(
            check_update_redirect(
                &relay,
                &parsed("https://handoff.whyknot.dev/dl/handoff.exe"),
                MAX_UPDATE_REDIRECTS,
            )
            .is_err()
        );
    }
}
