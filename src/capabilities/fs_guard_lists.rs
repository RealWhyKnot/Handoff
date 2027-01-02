pub(super) const SECRET_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".password-store",
];

pub(super) const SECRET_FILES: &[&str] = &[
    "consolehost_history.txt",
    "visual studio code host_history.txt",
    ".bash_history",
    ".zsh_history",
    ".sh_history",
    ".fish_history",
    "fish_history",
    ".python_history",
    ".psql_history",
    ".mysql_history",
    ".sqlite_history",
    ".node_repl_history",
    ".rediscli_history",
    ".lesshst",
    ".irb_history",
    ".gdb_history",
    ".lftp_history",
    ".git-credentials",
    ".netrc",
    "_netrc",
    ".pgpass",
    "pgpass.conf",
    ".my.cnf",
    ".npmrc",
    ".pypirc",
    ".boto",
    ".s3cfg",
    ".dockercfg",
    ".vault-token",
    "login data",
    "login data for account",
    "cookies",
    "extension cookies",
    "web data",
    "account web data",
    "local state",
    "ya passman data",
    "ya credit cards",
    "cookies.txt",
    "logins.json",
    "logins-backup.json",
    "key3.db",
    "key4.db",
    "cookies.sqlite",
    "signons.sqlite",
    "signedinuser.json",
    "sessionstore.jsonlz4",
    "sitemanager.xml",
    "recentservers.xml",
    "winscp.ini",
    "confcons.xml",
    "credentials.tfrc.json",
    "application_default_credentials.json",
    "access_tokens.db",
    "credentials.db",
    "c.pwd",
    "launcher_accounts.json",
    "launcher_accounts_microsoft_store.json",
    "wallet.dat",
    "unattend.xml",
    "autounattend.xml",
    "unattended.xml",
    "sysprep.inf",
    "sysprep.xml",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_ecdsa_sk",
    "id_ed25519_sk",
    "hiberfil.sys",
    "pagefile.sys",
];

pub(super) const SQLITE_SIDE_FILES: &[&str] = &["-journal", "-wal", "-shm"];

pub(super) const SECRET_PREFIXES: &[&str] = &[
    "ntuser.dat",
    "usrclass.dat",
    "swapfile.sys",
    "ssh_host_",
    "ssfn",
    "launcher_msa_credentials",
];

pub(super) const SECRET_EXTENSIONS: &[&str] = &[
    ".kdbx",
    ".kdb",
    ".keyx",
    ".pfx",
    ".p12",
    ".ppk",
    ".jks",
    ".keystore",
    ".psafe3",
    ".dpapi",
    ".key",
    ".pem",
    ".ovpn",
];

pub(super) const ENV_TEMPLATES: &[&str] = &["example", "sample", "template", "dist"];

pub(super) const DOCKER_PLAIN_FILES: &[&str] = &["daemon.json", "features.json"];

pub(super) const SECRET_TREES: &[&str] = &[
    "/windows/system32/config/",
    "/windows/system32/configstore/",
    "/windows/system32/microsoft/protect/",
    "/windows/repair/",
    "/windows/ntds/",
    "/programdata/microsoft/crypto/",
    "/programdata/microsoft/vault/",
    "/programdata/microsoft/wlansvc/profiles/",
    "/users/all users/microsoft/crypto/",
    "/users/all users/microsoft/vault/",
    "/appdata/roaming/microsoft/credentials/",
    "/appdata/local/microsoft/credentials/",
    "/appdata/roaming/microsoft/protect/",
    "/appdata/roaming/microsoft/vault/",
    "/appdata/local/microsoft/vault/",
    "/appdata/roaming/microsoft/crypto/",
    "/appdata/roaming/microsoft/systemcertificates/my/",
    "/appdata/local/microsoft/ngc/",
    "/appdata/local/microsoft/tokenbroker/",
    "/appdata/local/microsoft/identitycache/",
    "/appdata/local/microsoft/oneauth/",
    "/appdata/local/.identityservice/",
    "/appdata/roaming/discord/local storage/",
    "/local storage/",
    "/indexeddb/",
    "/telegram desktop/tdata/",
    "/appdata/roaming/signal/config.json/",
    "/appdata/roaming/signal/sql/",
    "/sessionstore-backups/",
    "/.config/gh/",
    "/appdata/roaming/github cli/",
    "/github-copilot/hosts.json/",
    "/github-copilot/apps.json/",
    "/gcloud/legacy_credentials/",
    "/.cargo/credentials/",
    "/.cargo/credentials.toml/",
    "/.m2/settings-security.xml/",
    "/composer/auth.json/",
    "/appdata/roaming/bitwarden/data.json/",
    "/appdata/local/1password/data/",
    "/appdata/roaming/dashlane/profiles/",
    "/appdata/local/steam/local.vdf/",
    "/exodus/exodus.wallet/",
    "/electrum/wallets/",
];

pub(super) const SYSTEM_TREES: &[&str] = &[
    "/windows/system32/",
    "/windows/syswow64/",
    "/windows/sysnative/",
    "/windows/tasks/",
    "/program files/",
    "/program files (x86)/",
];

pub(super) const SYSTEM_ROOT_SUBTREES: &[&str] =
    &["system32/", "syswow64/", "sysnative/", "tasks/"];

pub(super) const STARTUP_TREE: &str = "/start menu/programs/startup/";

pub(super) const HANDOFF_TREE: &str = "/whyknot/handoff/";

pub(super) const AUTORUN_TREES: &[&str] = &[
    "/appdata/local/microsoft/windowsapps/",
    "/appdata/roaming/microsoft/word/startup/",
    "/appdata/roaming/microsoft/excel/xlstart/",
    "/appdata/roaming/microsoft/templates/",
    "/appdata/roaming/microsoft/addins/",
];

pub(super) const SHELL_STARTUP_FILES: &[&str] =
    &[".bashrc", ".bash_profile", ".bash_login", ".profile"];

pub(super) const PROTECTED_ROOTS: &[&str] = &[
    "/",
    "/users/",
    "/programdata/",
    "/windows/",
    "/program files/",
    "/program files (x86)/",
];
