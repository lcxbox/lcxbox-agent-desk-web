//! Credential files whose content the device does not hand to the AI.
//!
//! The text read tool consults this fixed list before opening a file, and
//! checks the whole content for a PEM private-key block after reading it.
//! Home-relative entries match on the trailing path components, so they hold
//! for every user's home on every platform; both `/` and `\` separate
//! components and comparison ignores ASCII case. `*.key` is not listed because
//! Keynote documents share the extension.

/// The credential kind when `path` names a known credential file.
pub(crate) fn credential_kind(path: &std::path::Path) -> Option<&'static str> {
    let path = path.to_string_lossy().to_ascii_lowercase();
    let parts: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let (&name, dirs) = parts.split_last()?;
    let parent = dirs.last().copied().unwrap_or_default();
    let under = |sequence: &[&str]| {
        dirs.windows(sequence.len())
            .any(|window| window == sequence)
    };

    if parent == ".ssh" && name.starts_with("id_") && !name.ends_with(".pub") {
        return Some("ssh_private_key");
    }
    if parent == "ssh" && name.starts_with("ssh_host_") && name.ends_with("_key") {
        return Some("ssh_host_key");
    }
    if name.ends_with(".pem") || name.ends_with(".ppk") {
        return Some("private_key_file");
    }
    if (parent == ".aws" && name == "credentials") || under(&[".aws", "sso", "cache"]) {
        return Some("aws_credentials");
    }
    if parent == ".kube" && name == "config" {
        return Some("kubeconfig");
    }
    // `~/.config/gcloud` on Unix, `%APPDATA%\gcloud` on Windows.
    if (under(&[".config", "gcloud"]) || under(&["appdata", "roaming", "gcloud"]))
        && (matches!(
            name,
            "credentials.db" | "access_tokens.db" | "application_default_credentials.json"
        ) || dirs.contains(&"legacy_credentials"))
    {
        return Some("gcloud_credentials");
    }
    if under(&[".azure"])
        && matches!(
            name,
            "accesstokens.json"
                | "msal_token_cache.json"
                | "msal_token_cache.bin"
                | "service_principal_entries.json"
        )
    {
        return Some("azure_token_cache");
    }
    if parent == ".docker" && name == "config.json" {
        return Some("docker_config");
    }
    // `~/.gnupg` on Unix, `%APPDATA%\gnupg` on Windows.
    if under(&[".gnupg"]) || under(&["appdata", "roaming", "gnupg"]) {
        return Some("gnupg");
    }
    // `%APPDATA%\postgresql\pgpass.conf` is the Windows form of `.pgpass`.
    if name == ".pgpass" || (parent == "postgresql" && name == "pgpass.conf") {
        return Some("pgpass");
    }
    match name {
        ".netrc" | "_netrc" => return Some("netrc"),
        ".npmrc" => return Some("npmrc"),
        ".pypirc" => return Some("pypirc"),
        ".git-credentials" => return Some("git_credentials"),
        _ => {}
    }
    if name == ".env"
        || (name.starts_with(".env.")
            && !matches!(name, ".env.example" | ".env.sample" | ".env.template"))
    {
        return Some("env_file");
    }
    if parent == "etc" && matches!(name, "shadow" | "gshadow") {
        return Some("shadow");
    }
    None
}

/// Whether `text` contains a PEM private-key armour line such as
/// `-----BEGIN OPENSSH PRIVATE KEY-----`.
pub(crate) fn contains_private_key_block(text: &str) -> bool {
    const BEGIN: &str = "-----BEGIN ";
    text.match_indices(BEGIN).any(|(start, _)| {
        let rest = &text[start + BEGIN.len()..];
        rest.split_once("-----")
            .is_some_and(|(label, _)| !label.contains('\n') && label.contains("PRIVATE KEY"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn kind(path: &str) -> Option<&'static str> {
        credential_kind(Path::new(path))
    }

    #[test]
    fn known_credential_files_are_recognised() {
        for (path, expected) in [
            ("/home/alice/.ssh/id_ed25519", "ssh_private_key"),
            ("/Users/alice/.ssh/id_rsa", "ssh_private_key"),
            ("/etc/ssh/ssh_host_ed25519_key", "ssh_host_key"),
            ("/private/etc/ssh/ssh_host_rsa_key", "ssh_host_key"),
            ("/srv/tls/server.pem", "private_key_file"),
            ("/home/alice/keys/putty.PPK", "private_key_file"),
            ("/home/alice/.aws/credentials", "aws_credentials"),
            (
                "/home/alice/.aws/sso/cache/0123abcd.json",
                "aws_credentials",
            ),
            ("/home/alice/.kube/config", "kubeconfig"),
            (
                "/home/alice/.config/gcloud/application_default_credentials.json",
                "gcloud_credentials",
            ),
            (
                "/home/alice/.config/gcloud/legacy_credentials/a@example.com/adc.json",
                "gcloud_credentials",
            ),
            (
                "/home/alice/.azure/msal_token_cache.json",
                "azure_token_cache",
            ),
            ("/home/alice/.docker/config.json", "docker_config"),
            ("/home/alice/.netrc", "netrc"),
            ("/home/alice/.pgpass", "pgpass"),
            ("/home/alice/project/.npmrc", "npmrc"),
            ("/home/alice/.pypirc", "pypirc"),
            ("/home/alice/.git-credentials", "git_credentials"),
            ("/home/alice/.gnupg/private-keys-v1.d/ABCD.key", "gnupg"),
            ("/srv/app/.env", "env_file"),
            ("/srv/app/.env.production", "env_file"),
            ("/srv/app/.env.notes.txt", "env_file"),
            ("/etc/shadow", "shadow"),
            ("/etc/gshadow", "shadow"),
        ] {
            assert_eq!(kind(path), Some(expected), "{path}");
        }
    }

    #[test]
    fn windows_path_forms_are_recognised() {
        for (path, expected) in [
            (r"C:\Users\alice\.ssh\id_ed25519", "ssh_private_key"),
            (r"\\?\C:\Users\alice\.ssh\id_rsa", "ssh_private_key"),
            (r"C:\ProgramData\ssh\ssh_host_ed25519_key", "ssh_host_key"),
            (r"C:\Users\alice\.aws\credentials", "aws_credentials"),
            (r"C:\Users\alice\.kube\config", "kubeconfig"),
            (
                r"C:\Users\alice\AppData\Roaming\gcloud\credentials.db",
                "gcloud_credentials",
            ),
            (r"C:\Users\alice\AppData\Roaming\gnupg\pubring.kbx", "gnupg"),
            (
                r"C:\Users\alice\AppData\Roaming\postgresql\pgpass.conf",
                "pgpass",
            ),
            (r"C:\Users\alice\_netrc", "netrc"),
            (r"D:\work\app\.ENV", "env_file"),
        ] {
            assert_eq!(kind(path), Some(expected), "{path}");
        }
    }

    #[test]
    fn ordinary_files_are_not_credential_files() {
        for path in [
            "/home/alice/.ssh/id_ed25519.pub",
            "/home/alice/.ssh/known_hosts",
            "/home/alice/.ssh/config",
            "/etc/ssh/ssh_host_ed25519_key.pub",
            "/etc/ssh/sshd_config",
            "/srv/app/.env.example",
            "/srv/app/.env.sample",
            "/srv/app/.env.template",
            "/srv/app/env.txt",
            "/srv/app/notes.txt",
            "/Users/alice/Documents/talk.key",
            "/home/alice/.aws/config",
            "/home/alice/.config/gcloud/configurations/config_default",
            "/home/alice/.azure/azureProfile.json",
            "/home/alice/project/config.json",
            "/etc/passwd",
            "/home/alice/shadow",
            r"C:\Users\alice\Documents\report.docx",
        ] {
            assert_eq!(kind(path), None, "{path}");
        }
    }

    #[test]
    fn private_key_armour_is_detected_but_public_material_is_not() {
        for text in [
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----\n",
            "notes\n-----BEGIN RSA PRIVATE KEY-----\nMIIE\n",
            "x=1\n-----BEGIN ENCRYPTED PRIVATE KEY-----",
            "-----BEGIN PRIVATE KEY-----",
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\n",
        ] {
            assert!(contains_private_key_block(text), "{text}");
        }
        for text in [
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "-----BEGIN PUBLIC KEY-----\nMFkw\n-----END PUBLIC KEY-----\n",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA alice@host",
            "-----BEGIN NOTE\nPRIVATE KEY-----",
            "a private key is mentioned here",
        ] {
            assert!(!contains_private_key_block(text), "{text}");
        }
    }
}
