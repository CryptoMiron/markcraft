use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::i18n::t;

/// Каталог состояния XDG: `$XDG_STATE_HOME` или `~/.local/state`.
/// Одно место для черновика, окна, масштаба и каталога темы.
pub fn state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
}

/// Перевод строки, которым файл был записан. Документ в памяти всегда LF.
#[derive(Clone, Copy, PartialEq)]
enum Eol {
    Lf,
    Crlf,
    /// Классический Mac: перевод строки — один `\r`.
    Cr,
}

/// Отпечаток файла на диске: время правки и размер. Хватает, чтобы заметить
/// чужую запись, и не требует ни inotify, ни прав на каталог.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
}

/// Что стало с файлом с тех пор, как мы его читали или писали.
pub enum Disk {
    Same,
    Modified,
    Gone,
}

pub struct Doc {
    path: Option<PathBuf>,
    /// Текст без BOM, с LF. Это то, что видит редактор.
    pub text: String,
    /// Копия на момент последней записи, для «есть несохранённое».
    saved: String,
    eol: Eol,
    bom: bool,
    /// Отпечаток того, что мы сами читали или писали последним.
    stamp: Option<Stamp>,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    Some(Stamp {
        mtime: meta.modified().ok(),
        len: meta.len(),
    })
}

impl Doc {
    pub fn empty() -> Self {
        Self {
            path: None,
            text: String::new(),
            saved: String::new(),
            eol: Eol::Lf,
            bom: false,
            stamp: None,
        }
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
        let body = if bom { &bytes[3..] } else { &bytes[..] };
        // Не UTF-8 — честная ошибка: молча перекодировать чужой файл нельзя.
        let raw = String::from_utf8(body.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, t("error.utf8")))?;

        let crlf = raw.matches("\r\n").count();
        let cr = raw.matches('\r').count() - crlf;
        let lf = raw.matches('\n').count() - crlf;
        let eol = if crlf > lf && crlf > cr {
            Eol::Crlf
        } else if cr > lf && cr > crlf {
            Eol::Cr
        } else {
            Eol::Lf
        };
        let text = match eol {
            Eol::Crlf => raw.replace("\r\n", "\n"),
            // Смешанные переводы строк сводятся к преобладающему: иначе
            // одиночный \r остался бы в тексте как символ.
            Eol::Cr => raw.replace("\r\n", "\n").replace('\r', "\n"),
            Eol::Lf => raw,
        };

        Ok(Self {
            path: Some(path.to_owned()),
            saved: text.clone(),
            text,
            eol,
            bom,
            stamp: stamp_of(path),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn set_path(&mut self, path: PathBuf) {
        self.path = Some(path);
    }

    /// Возвращает true, если текст разошёлся с тем, что лежит на диске.
    pub fn set_text(&mut self, text: &str) -> bool {
        self.text.clear();
        self.text.push_str(text);
        self.text != self.saved
    }

    pub fn name(&self) -> String {
        self.path
            .as_deref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| t("file.untitled").to_owned())
    }

    /// Байты ровно в том виде, в каком файл лежал на диске.
    pub fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.text.len() + 3);
        if self.bom {
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        match self.eol {
            Eol::Lf => out.extend_from_slice(self.text.as_bytes()),
            Eol::Crlf => out.extend_from_slice(self.text.replace('\n', "\r\n").as_bytes()),
            Eol::Cr => out.extend_from_slice(self.text.replace('\n', "\r").as_bytes()),
        }
        out
    }

    /// Пишет через временный файл рядом: падение посреди записи не оставит
    /// обрезанный документ, а права исходного файла сохраняются.
    pub fn save(&mut self) -> io::Result<()> {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, t("error.no_path")))?;

        // Права уважаются: rename обошёл бы read-only, но это был бы чужой файл.
        if fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                t("error.read_only"),
            ));
        }

        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".markcraft-tmp");
        let tmp = PathBuf::from(tmp);

        fs::write(&tmp, self.bytes())?;
        if let Ok(meta) = fs::metadata(path) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        self.saved = self.text.clone();
        self.stamp = stamp_of(path);
        Ok(())
    }

    pub fn disk_state(&self) -> Disk {
        let Some(path) = self.path() else {
            return Disk::Same;
        };
        match stamp_of(path) {
            None => Disk::Gone,
            Some(stamp) if Some(stamp) == self.stamp => Disk::Same,
            Some(_) => Disk::Modified,
        }
    }

    /// «Оставить моё»: чужая запись принята как текущее состояние диска,
    /// чтобы не спрашивать об одном и том же файле повторно.
    pub fn accept_disk(&mut self) {
        if let Some(path) = self.path.clone() {
            self.stamp = stamp_of(&path);
        }
    }
}

/// Черновик, который переживает kill -9. Один файл на окно/документ:
/// `$XDG_STATE_HOME/markcraft/drafts/<key>.json`. Ключ — хэш пути документа
/// или отдельный ключ безымянного окна, поэтому окна не затирают друг друга.
pub mod draft {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub struct Draft {
        /// Ключ файла черновика: под ним же черновик пишется после восстановления.
        pub key: String,
        pub text: String,
        /// Файл, из которого черновик вырос, если он был.
        pub path: Option<PathBuf>,
    }

    fn dir() -> Option<PathBuf> {
        Some(state_dir()?.join("markcraft").join("drafts"))
    }

    /// Черновик старого формата (один на процесс): читаем один раз и удаляем.
    fn legacy_file() -> Option<PathBuf> {
        Some(state_dir()?.join("markcraft").join("draft"))
    }

    /// Ключ безымянного окна: уникален в пределах запуска.
    pub fn untitled_key() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!(
            "untitled-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Ключ черновика документа: хэш пути (FNV-1a), чтобы имя файла было
    /// коротким и без `/`; у безымянного окна — его собственный ключ.
    pub fn key_for(path: Option<&Path>, untitled: &str) -> String {
        let Some(path) = path else {
            return untitled.to_owned();
        };
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut hash: u64 = 0xcbf29ce484222325;
        for byte in absolute.as_os_str().as_encoded_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        format!("file-{hash:016x}")
    }

    fn parse(raw: &str, key: String) -> Option<Draft> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        Some(Draft {
            key,
            text: value["text"].as_str()?.to_owned(),
            path: value["path"].as_str().map(PathBuf::from),
        })
    }

    /// Атомарная запись через tmp + rename: падение посреди записи
    /// не оставит обрезанный JSON.
    pub fn write(key: &str, text: &str, path: Option<&Path>) -> io::Result<()> {
        let Some(dir) = dir() else { return Ok(()) };
        fs::create_dir_all(&dir)?;
        let file = dir.join(format!("{key}.json"));
        let payload = serde_json::json!({
            "path": path.map(|p| p.to_string_lossy().into_owned()),
            "text": text,
        });
        let mut tmp = file.as_os_str().to_owned();
        tmp.push(".markcraft-tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, payload.to_string())?;
        if let Err(e) = fs::rename(&tmp, &file) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Все черновики прошлого запуска. Файлы читаются и удаляются сразу,
    /// чтобы окно получило свой черновик ровно один раз; битый JSON не мешает
    /// остальным и не остаётся на диске.
    pub fn take_all() -> Vec<Draft> {
        let mut drafts = Vec::new();
        if let Some(dir) = dir()
            && let Ok(entries) = fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let file = entry.path();
                if file.extension().and_then(|e| e.to_str()) != Some("json") {
                    // Обрывок tmp от упавшей записи.
                    if file.to_string_lossy().ends_with(".markcraft-tmp") {
                        let _ = fs::remove_file(&file);
                    }
                    continue;
                }
                let key = file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_owned();
                let raw = fs::read_to_string(&file).ok();
                let _ = fs::remove_file(&file);
                if let Some(draft) = raw.as_deref().and_then(|r| parse(r, key)) {
                    drafts.push(draft);
                }
            }
        }
        if let Some(legacy) = legacy_file() {
            let raw = fs::read_to_string(&legacy).ok();
            let _ = fs::remove_file(&legacy);
            if let Some(draft) = raw.as_deref().and_then(|r| parse(r, "legacy".to_owned())) {
                drafts.push(draft);
            }
        }
        drafts.sort_by(|a, b| a.key.cmp(&b.key));
        drafts
    }

    pub fn clear(key: &str) {
        if let Some(dir) = dir() {
            let _ = fs::remove_file(dir.join(format!("{key}.json")));
        }
    }
}

/// Размер окна между запусками. Позиция не сохраняется: на Wayland её
/// назначает композитор, а в тайлинге она и не нужна.
pub mod geometry {
    use super::*;

    fn file() -> Option<PathBuf> {
        Some(state_dir()?.join("markcraft").join("window"))
    }

    pub fn read() -> Option<(i32, i32)> {
        let raw = fs::read_to_string(file()?).ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        Some((
            value["width"].as_i64()? as i32,
            value["height"].as_i64()? as i32,
        ))
    }

    pub fn write(width: i32, height: i32) {
        let Some(file) = file() else { return };
        if let Some(dir) = file.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let payload = serde_json::json!({ "width": width, "height": height });
        let _ = fs::write(file, payload.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixtures() -> Vec<PathBuf> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "md"))
            .collect();
        files.sort();
        assert!(files.len() >= 10, "фикстуры потерялись");
        files
    }

    #[test]
    fn roundtrip_is_byte_exact() {
        for path in fixtures() {
            let original = fs::read(&path).unwrap();
            let doc = Doc::open(&path).unwrap();
            assert_eq!(
                doc.bytes(),
                original,
                "порча при открытии/закрытии: {}",
                path.display()
            );
        }
    }

    #[test]
    fn save_writes_same_bytes() {
        let dir = std::env::temp_dir().join(format!("markcraft-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        for path in fixtures() {
            let copy = dir.join(path.file_name().unwrap());
            fs::copy(&path, &copy).unwrap();

            let mut doc = Doc::open(&copy).unwrap();
            doc.text.push('x');
            doc.save().unwrap();
            assert_eq!(
                fs::read(&copy).unwrap(),
                doc.bytes(),
                "запись не совпала с буфером: {}",
                copy.display()
            );

            // Переоткрытие не меняет документ: BOM и CRLF не удваиваются.
            let again = Doc::open(&copy).unwrap();
            assert_eq!(again.text, doc.text);
            assert_eq!(again.bytes(), doc.bytes());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn crlf_stays_crlf() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/crlf.md");
        let doc = Doc::open(&path).unwrap();
        assert!(doc.text.starts_with("# CRLF\n\n"));
        assert!(doc.bytes().windows(2).any(|w| w == b"\r\n"));
        assert!(!doc.bytes().windows(2).any(|w| w == b"\n\n"));
    }

    #[test]
    fn classic_mac_cr_stays_cr() {
        let dir = std::env::temp_dir().join(format!("markcraft-cr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mac.md");
        let original = b"# Mac\r\rsecond line\r";
        fs::write(&path, original).unwrap();

        let mut doc = Doc::open(&path).unwrap();
        assert_eq!(doc.text, "# Mac\n\nsecond line\n");
        assert_eq!(doc.bytes(), original);

        doc.text.push_str("third\n");
        doc.save().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"# Mac\r\rsecond line\rthird\r");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bom_is_kept() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/bom-utf8.md");
        let doc = Doc::open(&path).unwrap();
        assert!(doc.text.starts_with("# С BOM"));
        assert!(doc.bytes().starts_with(&[0xEF, 0xBB, 0xBF]));
    }

    #[test]
    fn disk_state_sees_outside_writes() {
        let dir = std::env::temp_dir().join(format!("markcraft-disk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.md");
        fs::write(&path, "# раз\n").unwrap();

        let mut doc = Doc::open(&path).unwrap();
        assert!(matches!(doc.disk_state(), Disk::Same));

        // Размер и mtime сдвигаются: чужая запись видна.
        fs::write(&path, "# раз\nдва\n").unwrap();
        assert!(matches!(doc.disk_state(), Disk::Modified));

        doc.accept_disk();
        assert!(matches!(doc.disk_state(), Disk::Same));

        // Своя запись тоже не считается чужой.
        doc.text.push_str("три\n");
        doc.save().unwrap();
        assert!(matches!(doc.disk_state(), Disk::Same));

        fs::remove_file(&path).unwrap();
        assert!(matches!(doc.disk_state(), Disk::Gone));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drafts_are_kept_per_window_and_taken_once() {
        // Отдельный XDG_STATE_HOME, чтобы не трогать настоящий черновик.
        let dir = std::env::temp_dir().join(format!("markcraft-draft-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };

        let a = draft::key_for(Some(Path::new("/tmp/a.md")), "untitled");
        let b = draft::key_for(Some(Path::new("/tmp/b.md")), "untitled");
        let u = draft::key_for(None, "untitled-1-0");
        assert_ne!(a, b, "разные документы — разные черновики");
        assert_eq!(u, "untitled-1-0", "безымянное окно живёт под своим ключом");

        draft::write(&a, "черновик A", Some(Path::new("/tmp/a.md"))).unwrap();
        draft::write(&b, "черновик B", Some(Path::new("/tmp/b.md"))).unwrap();
        draft::write(&u, "безымянный", None).unwrap();

        // Очистка одного окна не трогает черновики других.
        draft::clear(&a);
        let taken = draft::take_all();
        assert_eq!(taken.len(), 2, "остались два чужих черновика");
        let b_draft = taken.iter().find(|d| d.key == b).expect("черновик B");
        assert_eq!(b_draft.text, "черновик B");
        assert_eq!(b_draft.path.as_deref(), Some(Path::new("/tmp/b.md")));
        let u_draft = taken.iter().find(|d| d.key == u).expect("безымянный");
        assert_eq!(u_draft.path, None);
        assert!(
            draft::take_all().is_empty(),
            "черновики не должны читаться дважды"
        );

        // После атомарной записи обрывка tmp не остаётся.
        draft::write(&a, "ещё", Some(Path::new("/tmp/a.md"))).unwrap();
        let leftovers: Vec<_> = fs::read_dir(dir.join("markcraft/drafts"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().to_string_lossy().ends_with(".markcraft-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp-файл остался после записи");
        draft::clear(&a);

        // Битый JSON и черновик старого формата не мешают друг другу.
        fs::write(dir.join("markcraft/drafts/broken.json"), "не json").unwrap();
        fs::write(dir.join("markcraft/draft"), "тоже не json").unwrap();
        assert!(draft::take_all().is_empty(), "битые черновики пропускаются");
        assert!(
            !dir.join("markcraft/drafts/broken.json").exists()
                && !dir.join("markcraft/draft").exists(),
            "битые файлы удаляются"
        );

        // Старый одиночный черновик читается один раз.
        let legacy = serde_json::json!({ "path": "/tmp/old.md", "text": "старый" });
        fs::write(dir.join("markcraft/draft"), legacy.to_string()).unwrap();
        let old = draft::take_all();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].text, "старый");
        assert_eq!(old[0].path.as_deref(), Some(Path::new("/tmp/old.md")));

        fs::remove_dir_all(&dir).unwrap();
    }
}
