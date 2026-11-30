//! Ключ сервисного аккаунта из файла секрета (поле `key_file` файла настроек HTTP-режима).
//!
//! Единственное исключение из правила «ключ только в системном хранилище»: в контейнере
//! (Docker, Kubernetes) системного хранилища нет, и ключ приходит файлом секрета
//! (`/run/secrets/...`). Файл должен быть обычным файлом без прав для группы и остальных
//! (0600 или 0400): ключ, который может прочитать любой пользователь хоста, — ошибка
//! запуска, а не предупреждение. Права проверяются у уже открытого файла (`fstat`), поэтому
//! подмена файла между проверкой и чтением не проходит. Символическая ссылка допускается
//! (так монтирует секреты Kubernetes): проверяется файл, на который она ведёт.
//!
//! Содержимое файла и путь к нему в ответы MCP не попадают; в тексте ошибки разбора — только
//! причина без фрагментов ключа ([`play_console_api::KeyError`]).

use std::io::Read;
use std::path::Path;

use anyhow::{Context as _, anyhow, bail};
use play_console_api::ServiceAccountKey;
use play_console_api::key::MAX_KEY_FILE_BYTES;
use zeroize::Zeroizing;

/// Читает и проверяет JSON-ключ сервисного аккаунта из файла секрета.
pub fn load(path: &Path) -> anyhow::Result<ServiceAccountKey> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("cannot open the key file {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("cannot read the key file {}", path.display()))?;
    if !metadata.is_file() {
        bail!("the key file {} is not a regular file", path.display());
    }
    check_permissions(path, &metadata)?;
    // Лимит + 1: файл больше лимита распознаётся без чтения его целиком.
    let limit = MAX_KEY_FILE_BYTES as u64 + 1;
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(limit)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read the key file {}", path.display()))?;
    if bytes.len() > MAX_KEY_FILE_BYTES {
        bail!(
            "the key file {} is larger than {MAX_KEY_FILE_BYTES} bytes: it is not a service \
             account key",
            path.display()
        );
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("the key file {} is not UTF-8 text", path.display()))?;
    ServiceAccountKey::parse(text).map_err(|err| {
        anyhow!(
            "the key file {} is not a valid service account key: {err}",
            path.display()
        )
    })
}

#[cfg(unix)]
fn check_permissions(path: &Path, metadata: &std::fs::Metadata) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "the key file {} is accessible by other users (mode {mode:04o}): allow access \
             only for its owner (chmod 600, or mode 0400 for a Docker secret)",
            path.display()
        );
    }
    Ok(())
}

/// Без прав Unix проверить, что файл закрыт от других пользователей, нельзя, а файлы
/// секретов Docker и Kubernetes — механизм Linux: на других системах ключ берётся из
/// системного хранилища.
#[cfg(not(unix))]
fn check_permissions(path: &Path, _metadata: &std::fs::Metadata) -> anyhow::Result<()> {
    bail!(
        "`key_file` {} is supported only on Unix (Docker and Kubernetes secrets); store the key \
         in the system keychain with `play-console-mcp auth login` instead",
        path.display()
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::testing::generated_key_json;

    fn write(dir: &Path, name: &str, text: &str, mode: u32) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn reads_owner_only_key_file() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o600, 0o400] {
            let path = write(
                dir.path(),
                &format!("key-{mode:o}"),
                &generated_key_json("p"),
                mode,
            );
            let key = load(&path).unwrap();
            assert_eq!(key.project_id().as_str(), "p");
        }
        // Ссылка на закрытый файл (так монтирует секреты Kubernetes) допускается.
        let target = dir.path().join("key-600");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(load(&link).is_ok());
    }

    #[test]
    fn rejects_open_or_broken_key_files() {
        let dir = tempfile::tempdir().unwrap();
        let json = generated_key_json("p");
        for mode in [0o644, 0o640, 0o604, 0o660] {
            let path = write(dir.path(), &format!("key-{mode:o}"), &json, mode);
            let err = load(&path).unwrap_err().to_string();
            assert!(err.contains("accessible by other users"), "{err}");
            assert!(err.contains(&format!("{mode:04o}")), "{err}");
            assert!(!err.contains("PRIVATE"), "{err}");
        }

        let err = load(&dir.path().join("missing")).unwrap_err().to_string();
        assert!(err.contains("cannot open the key file"), "{err}");
        let err = load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{err}");

        let path = write(
            dir.path(),
            "big",
            &"x".repeat(MAX_KEY_FILE_BYTES + 1),
            0o600,
        );
        let err = load(&path).unwrap_err().to_string();
        assert!(err.contains("larger than"), "{err}");

        // Ошибка разбора не повторяет содержимое файла.
        let broken = json.replace("service_account", "authorized_user");
        let path = write(dir.path(), "broken", &broken, 0o600);
        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("not a valid service account key"), "{err}");
        assert!(
            !err.contains("PRIVATE KEY") && !err.contains("publisher@"),
            "{err}"
        );
    }
}
