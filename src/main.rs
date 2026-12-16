mod doc;
mod i18n;
mod theme;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{
    Application, ApplicationWindow, ButtonsType, DialogFlags, FileChooserAction, FileChooserNative,
    MessageDialog, MessageType, ResponseType,
};
use javascriptcore::ValueExt;
use webkit2gtk::{LoadEvent, UserContentManager, UserContentManagerExt, WebView, WebViewExt};

use doc::{Disk, Doc, draft, geometry};
use i18n::{t, tf};
use theme::Theme;

const UI_HTML: &str = include_str!("../ui/built.html");

/// Страница со словарём и палитрой. Тема вставляется в `<style id="mc-theme">`
/// сразу, чтобы первый кадр был уже тёмным/светлым по Omarchy, а не белым
/// до прихода `window.mc.theme(...)`. Подстановка идёт до бандла: EditorView
/// создаётся с переведёнными placeholder и phrases.
fn page_html(theme: &Theme) -> String {
    UI_HTML
        .replace("/*__I18N__*/", &i18n::js())
        .replace("/*__THEME__*/", &page_css(theme))
}

/// CSS страницы: палитра, масштаб и ширина колонки. Один источник для
/// первой вставки в HTML и для обновления темы через JS.
fn page_css(theme: &Theme) -> String {
    format!(
        "{}\n.cm-editor .cm-scroller{{font-size:{}px}}\n.cm-editor .cm-content{{max-width:min({}px, 100%)}}",
        theme.css(),
        theme.scaled(16.0),
        theme.column()
    )
}

/// Нужно ли перезагружать страницу: от папки документа зависит база
/// относительных картинок. На старте база уже стоит по файлу из argv,
/// поэтому повторной загрузки нет.
fn page_reload_needed(page_dir: Option<&Path>, file: &Path) -> bool {
    page_dir != file.parent()
}

/// Цвет фона для GTK/WebView: до первой отрисовки страницы WebKit рисует
/// свой белый фон, и окно мигает им при загрузке.
fn theme_rgba(color: &str) -> gtk::gdk::RGBA {
    gtk::gdk::RGBA::parse(color).unwrap_or_else(|_| gtk::gdk::RGBA::new(0.1, 0.1, 0.1, 1.0))
}
const AUTOSAVE: Duration = Duration::from_millis(1200);
const DRAFT_EVERY: Duration = Duration::from_millis(300);
/// Как часто проверяем, не изменил ли файл кто-то снаружи. Дешевле inotify
/// и не требует прав на каталог.
const WATCH_EVERY: Duration = Duration::from_millis(700);

/// Окна, открытые по файлу: путь → окно. Нужен, чтобы повторный запуск
/// с тем же файлом поднимал уже открытое окно, а не плодил копии.
type OpenFiles = Rc<RefCell<Vec<(PathBuf, ApplicationWindow)>>>;

struct App {
    window: ApplicationWindow,
    /// Окно уничтожено. Флаг ставят в connect_destroy, читают таймеры и реестр:
    /// замыкания на WebView держат App живым и после закрытия окна.
    alive: Cell<bool>,
    webview: WebView,
    doc: RefCell<Doc>,
    dirty: Cell<bool>,
    /// Автосейв уже запланирован: второй таймер не нужен, первый возьмёт свежий текст.
    pending: Cell<bool>,
    /// Восстановленный черновик не пишется в файл, пока пользователь не сохранит сам.
    recovered: Cell<bool>,
    /// Черновик уже запланирован: пишем через 300 мс после последней буквы,
    /// а не на каждую (burst из семи символов даёт одну запись).
    draft_pending: Cell<bool>,
    /// Открыт вопрос «сохранить?»: пока пользователь не решил, в файл не пишем.
    asking: Cell<bool>,
    /// Файл изменился снаружи и пользователь ещё не решил, что делать.
    conflict: Cell<bool>,
    /// Файл больше не пишем сами: удалён снаружи или не читается (например,
    /// не UTF-8). Автосейв ждёт явного Ctrl+S, повторно не спрашиваем.
    detached: Cell<bool>,
    /// Ключ черновика безымянного окна; у документа с путём ключ — от пути.
    draft_key: RefCell<String>,
    /// Что показать, когда страница догрузилась: черновик важнее файла из argv.
    restore: RefCell<Option<draft::Draft>>,
    /// Файл из argv, ещё не открытый. Забирается один раз в start():
    /// иначе каждая перезагрузка страницы снова открывала бы его.
    initial: RefCell<Option<PathBuf>>,
    /// Папка, под которую загружена текущая страница (база картинок).
    base_dir: RefCell<Option<PathBuf>>,
    /// Палитра и масштаб из Omarchy. Перечитывается при смене темы.
    theme: RefCell<Theme>,
    /// Мониторы каталога темы. Держим здесь: локальная переменная умерла бы
    /// вместе с build_window, и смена темы перестала бы замечаться.
    monitors: RefCell<Vec<gtk::gio::FileMonitor>>,
    /// Приложение и реестр окон: нужны, чтобы Ctrl+N и открытие файла
    /// создавали окно здесь, а не через второй процесс.
    app: Application,
    open_files: OpenFiles,
}

impl App {
    fn refresh_title(&self) {
        let star = if self.dirty.get() { "* " } else { "" };
        self.window
            .set_title(&format!("{star}{} — MarkCraft", self.doc.borrow().name()));
    }

    /// Отдаёт странице палитру и размер текста. Вызывается и при смене темы.
    fn apply_theme(&self) {
        let theme = self.theme.borrow();
        theme::apply_gtk(&theme);
        // Фон WebView до и между отрисовками страницы: иначе белая вспышка.
        self.webview
            .set_background_color(&theme_rgba(&theme.background));
        let css = page_css(&theme);
        if std::env::var_os("MC_DEBUG").is_some() {
            eprintln!("css: {css}");
        }
        self.webview.evaluate_javascript(
            &format!("window.mc && window.mc.theme({})", serde_json::json!(css)),
            None,
            None,
            None::<&gtk::gio::Cancellable>,
            |_| {},
        );
    }

    /// Перечитывает тему с диска: Omarchy переключил палитру.
    fn reload_theme(&self) {
        let fresh = Theme::load();
        if *self.theme.borrow() == fresh {
            return;
        }
        *self.theme.borrow_mut() = fresh;
        self.apply_theme();
    }

    fn push(&self) {
        let payload = serde_json::json!({
            "text": self.doc.borrow().text,
            "name": self.doc.borrow().name(),
            "path": self.status_path(),
        });
        self.webview.evaluate_javascript(
            &format!("window.mc.loaded({payload})"),
            None,
            None,
            None::<&gtk::gio::Cancellable>,
            |_| {},
        );
        self.refresh_title();
    }

    /// Путь для статусбара: абсолютный, домашний каталог сокращён до `~`.
    fn status_path(&self) -> Option<String> {
        let doc = self.doc.borrow();
        let path = doc.path()?;
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && let Ok(rest) = absolute.strip_prefix(&home)
        {
            return Some(format!("~/{}", rest.display()));
        }
        Some(absolute.display().to_string())
    }

    /// Обновляет только путь в статусбаре: текст и курсор не трогаем.
    fn refresh_path(&self) {
        let path = self.status_path();
        self.webview.evaluate_javascript(
            &format!("window.mc && window.mc.path({})", serde_json::json!(path)),
            None,
            None,
            None::<&gtk::gio::Cancellable>,
            |_| {},
        );
    }

    /// Реестр «путь → окно» должен совпадать с тем, что реально открыто.
    fn remember_path(&self, path: &Path) {
        // Мёртвое окно в реестре — мина: следующий `open` вызовет на нём
        // present(), и GTK упадёт в g_menu_model_get_n_items(NULL).
        if !self.alive.get() {
            return;
        }
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let mut open = self.open_files.borrow_mut();
        open.retain(|(_, window)| window != &self.window);
        open.retain(|(other, _)| other != &key);
        open.push((key, self.window.clone()));
    }

    /// Новый путь документа: реестр окон и статусбар. Черновик прежнего
    /// ключа (безымянное окно или старый файл) больше не нужен.
    fn adopt_path(&self, path: PathBuf) {
        let old_key = self.draft_key();
        self.doc.borrow_mut().set_path(path.clone());
        self.remember_path(&path);
        self.refresh_path();
        draft::clear(&old_key);
    }

    /// Ключ черновика этого окна: путь документа или ключ безымянного окна.
    fn draft_key(&self) -> String {
        draft::key_for(self.doc.borrow().path(), &self.draft_key.borrow())
    }

    /// Пишет черновик только своего окна.
    fn write_draft(&self) {
        let doc = self.doc.borrow();
        let key = draft::key_for(doc.path(), &self.draft_key.borrow());
        let _ = draft::write(&key, &doc.text, doc.path());
    }

    /// Ctrl+клик: относительный файл — в MarkCraft, остальное — системе.
    fn open_link(self: &Rc<Self>, href: &str) {
        let base = self
            .doc
            .borrow()
            .path()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .or_else(|| std::env::current_dir().ok());
        match link_target(base.as_deref(), href) {
            Link::Open(path) if is_doc(&path) => {
                let key = path.canonicalize().unwrap_or(path);
                let current = self.doc.borrow().path().and_then(|p| p.canonicalize().ok());
                if current.as_ref() == Some(&key) {
                    return;
                }
                let open = self.open_files.borrow();
                let existing = open
                    .iter()
                    .find(|(p, _)| p == &key)
                    .map(|(_, window)| window.clone());
                drop(open);
                if let Some(window) = existing {
                    window.present();
                    return;
                }
                build_window(&self.app, Some(key), &self.open_files, None);
            }
            Link::Open(path) => {
                let uri = gtk::gio::File::for_path(&path).uri();
                let _ = gtk::show_uri_on_window(Some(&self.window), uri.as_str(), 0);
            }
            Link::Missing(path) => {
                let text = tf("error.not_found", &[("path", &path.display().to_string())]);
                error(&self.window, &text);
            }
            Link::External => {
                let _ = gtk::show_uri_on_window(Some(&self.window), href, 0);
            }
        }
    }

    /// Первый показ документа после загрузки страницы.
    fn start(&self) {
        self.apply_theme();
        if let Some(draft) = self.restore.borrow_mut().take() {
            // Черновик важнее файла из argv: initial больше не нужен.
            self.initial.borrow_mut().take();
            let path = draft.path.clone();
            if let Some(path) = &path {
                self.adopt_path(path.clone());
            }
            self.doc.borrow_mut().set_text(&draft.text);
            self.recovered.set(true);
            self.dirty.set(true);
            // У восстановленного документа с путём база картинок могла
            // ещё не стоять (окно без файла из argv) — тогда перезагружаем.
            if path.is_some_and(|path| page_reload_needed(self.base_dir.borrow().as_deref(), &path))
            {
                self.reload_page();
            } else {
                self.push();
            }
            return;
        }
        if let Some(path) = self.initial.borrow_mut().take() {
            self.load(&path);
            return;
        }
        self.push();
    }

    fn set_text(self: &Rc<Self>, text: &str) {
        self.dirty.set(self.doc.borrow_mut().set_text(text));
        self.refresh_title();
        if !self.dirty.get() {
            return;
        }
        self.schedule_draft();
        self.schedule_save();
    }

    fn schedule_draft(self: &Rc<Self>) {
        if self.draft_pending.get() {
            return;
        }
        self.draft_pending.set(true);
        let later = self.clone();
        gtk::glib::timeout_add_local_once(DRAFT_EVERY, move || {
            later.draft_pending.set(false);
            // Закрытое окно не оставляет черновик: иначе следующий запуск
            // предложит восстановить текст, который пользователь уже закрыл.
            if !later.alive.get() {
                return;
            }
            later.write_draft();
        });
    }

    fn schedule_save(self: &Rc<Self>) {
        if self.pending.get() {
            return;
        }
        self.pending.set(true);
        let later = self.clone();
        gtk::glib::timeout_add_local_once(AUTOSAVE, move || {
            later.pending.set(false);
            // Окно уже закрыто (а Rc держит его живым до конца процесса):
            // писать в файл после ответа «не сохранять» нельзя.
            if !later.alive.get() {
                return;
            }
            later.write_draft();
            // shortcut: автосейв в файл только для документа с путём и не восстановленного;
            // watcher внешних изменений — S1b.
            // Условие в отдельную переменную: RefCell-borrow в `if` живёт до конца ветки
            // и паникует на borrow_mut внутри write.
            let has_path = later.doc.borrow().path().is_some();
            if has_path
                && !later.recovered.get()
                && !later.asking.get()
                && !later.conflict.get()
                && !later.detached.get()
            {
                // Чужая запись между тиками watcher'а: не затираем молча,
                // отдаём решение check_disk (спросить или перечитать).
                let same = matches!(later.doc.borrow().disk_state(), Disk::Same);
                if same {
                    later.write(false);
                } else {
                    later.check_disk();
                }
            }
        });
    }

    fn save(&self) -> bool {
        self.write(true)
    }

    /// show_error = false для автосейва: диалог каждые 1.2 с — не помощь.
    fn write(&self, show_error: bool) -> bool {
        let has_path = self.doc.borrow().path().is_some();
        if !has_path {
            let Some(path) = choose(&self.window, FileChooserAction::Save, t("file.save_as"))
            else {
                return false;
            };
            self.adopt_path(with_md(path));
        }
        // Результат в переменную: borrow_mut в `if let` держится всю ветку, а внутри
        // неё открывается модальный диалог с вложенным циклом событий — таймер
        // автосейва в этот момент паникует на borrow.
        let result = self.doc.borrow_mut().save();
        if let Err(e) = result {
            if show_error {
                error(
                    &self.window,
                    &tf("error.save", &[("error", &e.to_string())]),
                );
            }
            return false;
        }
        draft::clear(&self.draft_key());
        self.recovered.set(false);
        self.detached.set(false);
        self.dirty.set(false);
        self.refresh_title();
        true
    }

    fn save_as(&self) {
        let Some(path) = choose(&self.window, FileChooserAction::Save, t("file.save_as")) else {
            return;
        };
        self.adopt_path(with_md(path));
        self.save();
    }

    /// Возвращает false, если файл не прочитался (ошибка уже показана):
    /// watcher'у это нужно, чтобы не повторять попытку каждые 700 мс.
    fn load(&self, path: &Path) -> bool {
        match Doc::open(path) {
            Ok(doc) => {
                let old_key = self.draft_key();
                let same_dir = !page_reload_needed(self.base_dir.borrow().as_deref(), path);
                *self.doc.borrow_mut() = doc;
                self.remember_path(path);
                self.detached.set(false);
                // Всё, что было в редакторе, заменено диском: несохранённого нет,
                // и черновик от прежнего буфера больше не нужен.
                self.dirty.set(false);
                self.recovered.set(false);
                draft::clear(&old_key);
                if same_dir {
                    self.push();
                } else {
                    // Картинки резолвятся от папки документа: другая папка — другая база.
                    self.reload_page();
                }
                true
            }
            Err(e) => {
                error(&self.window, &format!("{}: {e}", path.display()));
                false
            }
        }
    }

    /// Перечитывает файл с диска и гасит watcher на время диалога ошибки:
    /// модальный диалог крутит вложенный цикл событий, и без флага следующий
    /// тик открыл бы второй диалог поверх первого. Если файл не читается
    /// (не UTF-8, нет прав), отцепляемся до явного Ctrl+S.
    fn reload_from_disk(&self, path: &Path) {
        self.conflict.set(true);
        let ok = self.load(path);
        self.conflict.set(false);
        if !ok {
            self.detached.set(true);
            self.doc.borrow_mut().accept_disk();
        }
    }

    /// Перезагружает страницу с базой текущего документа и снова отдаёт текст.
    fn reload_page(&self) {
        let dir = self
            .doc
            .borrow()
            .path()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        *self.base_dir.borrow_mut() = dir;
        let base = self.base_dir.borrow().as_deref().map(base_uri);
        let html = page_html(&self.theme.borrow());
        self.webview.load_html(&html, base.as_deref());
    }

    /// Ctrl+= / Ctrl+- / Ctrl+0: 10% за шаг, 0 — сброс к масштабу рабочего стола.
    fn zoom(&self, step: i32) {
        let mut theme = self.theme.borrow_mut();
        let next = match step {
            0 => 1.0,
            s if s > 0 => theme.zoom + 0.1,
            _ => theme.zoom - 0.1,
        };
        theme.set_zoom(next);
        drop(theme);
        self.apply_theme();
    }

    /// Ctrl+N: новое пустое окно в этом же процессе.
    fn new_window(&self) {
        build_window(&self.app, None, &self.open_files, None);
    }

    fn open_dialog(&self) {
        if !self.maybe_save() {
            return;
        }
        if let Some(path) = choose(&self.window, FileChooserAction::Open, t("file.open")) {
            self.load(&path);
        }
    }

    /// Раз в WATCH_EVERY смотрим на файл. Модальный диалог крутит вложенный цикл
    /// событий, поэтому таймер продолжает тикать — флаги conflict/asking гасят его.
    fn watch_disk(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        gtk::glib::timeout_add_local(WATCH_EVERY, move || match weak.upgrade() {
            Some(app) if app.alive.get() => {
                app.check_disk();
                gtk::glib::ControlFlow::Continue
            }
            // Окно закрыто: снимаем источник, иначе он тикает до конца процесса
            // и перечитывает файлы в мёртвый App.
            _ => gtk::glib::ControlFlow::Break,
        });
    }

    fn check_disk(self: &Rc<Self>) {
        if self.asking.get() || self.conflict.get() || self.recovered.get() {
            return;
        }
        if self.doc.borrow().path().is_none() {
            return;
        }
        let state = self.doc.borrow().disk_state();
        match state {
            Disk::Same => self.detached.set(false),
            Disk::Modified => {
                // Без своих правок терять нечего: молча берём версию с диска.
                // Спрашивать вредно — «оставить моё» оставило бы в буфере
                // устаревший текст, который следующий автосейв записал бы поверх чужого.
                if self.dirty.get() {
                    self.resolve_external(false);
                } else {
                    let path = self.doc.borrow().path().map(Path::to_path_buf);
                    if let Some(path) = path {
                        self.reload_from_disk(&path);
                    }
                }
            }
            Disk::Gone => {
                if !self.detached.get() {
                    self.resolve_external(true);
                }
            }
        }
    }

    /// true — файл исчез. Перечитать нельзя, поэтому «сохранить заново».
    fn resolve_external(self: &Rc<Self>, gone: bool) {
        self.conflict.set(true);
        let reload = if gone {
            ask_dialog(
                &self.window,
                t("external.gone"),
                t("common.save_again"),
                t("common.keep_as_is"),
            )
        } else {
            ask_dialog(
                &self.window,
                t("external.changed"),
                t("common.reread"),
                t("common.keep_mine"),
            )
        };
        self.conflict.set(false);

        if reload {
            if gone {
                // Перечитывать нечего: возвращаем файл из того, что в редакторе.
                // Пока запись не удалась, про удаление повторно не спрашиваем;
                // write() сбросит detached, когда файл действительно создан.
                self.detached.set(true);
                self.write(true);
            } else {
                let path = self.doc.borrow().path().map(Path::to_path_buf);
                if let Some(path) = path {
                    self.reload_from_disk(&path);
                }
            }
        } else {
            // «Оставить моё»: чужая запись принята как состояние диска,
            // иначе вопрос повторялся бы каждые 700 мс. Автосейв, который
            // отработал впустую за время диалога, взводим заново — иначе
            // «оставить моё» осталось бы только в памяти.
            self.doc.borrow_mut().accept_disk();
            // Удалённый файл не пересоздаём молча: автосейв ждёт явного Ctrl+S.
            self.detached.set(gone);
            if self.dirty.get() && !gone {
                self.schedule_save();
            }
        }
    }

    /// Спрашивает про несохранённое. false — пользователь передумал.
    fn maybe_save(&self) -> bool {
        if !self.dirty.get() {
            draft::clear(&self.draft_key());
            return true;
        }
        self.asking.set(true);
        let response = ask_save_changes(&self.window);
        self.asking.set(false);
        match response {
            ResponseType::Yes => self.save(),
            // «Не сохранять» значит и «не восстанавливать»: иначе выброшенный
            // текст всплывёт при следующем запуске.
            ResponseType::No => {
                draft::clear(&self.draft_key());
                true
            }
            _ => false,
        }
    }
}

fn with_md(path: PathBuf) -> PathBuf {
    if path.extension().is_none() {
        path.with_extension("md")
    } else {
        path
    }
}

enum Link {
    Open(PathBuf),
    Missing(PathBuf),
    External,
}

/// Процент-кодирование markdown-ссылки: `My%20Doc.md` → `My Doc.md`.
/// None — декодировать нечего или результат не UTF-8; тогда путь остаётся как есть.
fn percent_decode(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return None;
    }
    let bytes = raw.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut decoded = false;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push((hi * 16 + lo) as u8);
            decoded = true;
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    if !decoded {
        return None;
    }
    String::from_utf8(out).ok()
}

/// Куда ведёт Ctrl+клик: локальный файл, отсутствующий файл или внешний адрес.
fn link_target(base: Option<&Path>, href: &str) -> Link {
    let raw = href.split('#').next().unwrap_or_default();
    if raw.is_empty()
        || raw.contains("://")
        || raw.starts_with("mailto:")
        || raw.starts_with("tel:")
    {
        return Link::External;
    }
    let decoded = percent_decode(raw);
    let raw = decoded.as_deref().unwrap_or(raw);
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = base {
        base.join(path)
    } else {
        path.to_path_buf()
    };
    if path.exists() {
        Link::Open(path)
    } else {
        Link::Missing(path)
    }
}

/// Расширения, которые MarkCraft открывает как текст. Один список на `is_doc`
/// и на фильтр диалога, чтобы они не разъехались.
const DOC_EXTENSIONS: [&str; 3] = ["md", "markdown", "txt"];

fn is_doc(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| DOC_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

fn choose(parent: &ApplicationWindow, action: FileChooserAction, title: &str) -> Option<PathBuf> {
    let native = FileChooserNative::new(Some(title), Some(parent), action, None, None);
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Markdown"));
    // GtkFileFilter сравнивает шаблоны с учётом регистра: NOTES.MD без
    // верхнего регистра не показать. Плюс «Все файлы», чтобы открывался
    // любой текст без расширения.
    for pattern in ["*.md", "*.markdown", "*.txt", "*.MD", "*.MARKDOWN", "*.TXT"] {
        filter.add_pattern(pattern);
    }
    native.add_filter(filter);
    let all = gtk::FileFilter::new();
    all.set_name(Some(t("file.all")));
    all.add_pattern("*");
    native.add_filter(all);
    if native.run() == ResponseType::Accept {
        native.file().and_then(|f| f.path())
    } else {
        None
    }
}

/// База для относительных картинок: URI каталога с завершающим `/`.
/// `file://{path}` ломается на `#`, `?` и `%` в имени каталога.
fn base_uri(dir: &Path) -> String {
    let uri = gtk::gio::File::for_path(dir).uri().to_string();
    if uri.ends_with('/') {
        uri
    } else {
        format!("{uri}/")
    }
}

fn ask_save_changes(parent: &ApplicationWindow) -> ResponseType {
    let dialog = MessageDialog::new(
        Some(parent),
        DialogFlags::MODAL,
        MessageType::Question,
        ButtonsType::None,
        t("unsaved.message"),
    );
    dialog.add_button(t("common.cancel"), ResponseType::Cancel);
    dialog.add_button(t("common.dont_save"), ResponseType::No);
    dialog.add_button(t("common.save"), ResponseType::Yes);
    dialog.set_default_response(ResponseType::Yes);
    let response = dialog.run();
    dialog.close();
    response
}

/// Две кнопки, первая — действие по умолчанию. true — нажата первая.
fn ask_dialog(parent: &ApplicationWindow, text: &str, accept: &str, reject: &str) -> bool {
    let dialog = MessageDialog::new(
        Some(parent),
        DialogFlags::MODAL,
        MessageType::Question,
        ButtonsType::None,
        text,
    );
    dialog.add_button(reject, ResponseType::No);
    dialog.add_button(accept, ResponseType::Yes);
    dialog.set_default_response(ResponseType::Yes);
    let response = dialog.run();
    dialog.close();
    response == ResponseType::Yes
}

/// Ctrl+? / F1: список клавиш. Один диалог вместо отдельного окна.
fn help(parent: &ApplicationWindow) {
    // Текст простой, без разметки: set_secondary_markup в этом наборе
    // фич gtk-rs недоступен, а ради заголовков заводить свой Dialog — лишний код.
    let keys = t("help.body");
    let dialog = MessageDialog::new(
        Some(parent),
        DialogFlags::MODAL,
        MessageType::Info,
        ButtonsType::None,
        keys,
    );
    dialog.set_title(t("help.title"));
    dialog.add_button(t("common.close"), ResponseType::Close);
    dialog.set_default_response(ResponseType::Close);
    dialog.run();
    dialog.close();
}

/// Копирует документ как HTML с текстовым запасным вариантом: вставка
/// в почту или редактор сохранит оформление, в терминал — текст.
fn copy_html(html: &str, text: &str) {
    use gtk::{TargetEntry, TargetFlags};
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    let targets = [
        TargetEntry::new("text/html", TargetFlags::empty(), 0),
        TargetEntry::new("text/plain;charset=utf-8", TargetFlags::empty(), 1),
        TargetEntry::new("UTF8_STRING", TargetFlags::empty(), 1),
        TargetEntry::new("STRING", TargetFlags::empty(), 1),
        TargetEntry::new("TEXT", TargetFlags::empty(), 1),
    ];
    let html = html.to_owned();
    let text = text.to_owned();
    clipboard.set_with_data(&targets, move |_, selection, info| {
        if info == 0 {
            selection.set(&selection.target(), 8, html.as_bytes());
        } else {
            selection.set_text(&text);
        }
    });
}

fn error(parent: &ApplicationWindow, text: &str) {
    let dialog = MessageDialog::new(
        Some(parent),
        DialogFlags::MODAL,
        MessageType::Error,
        ButtonsType::None,
        text,
    );
    dialog.add_button(t("common.close"), ResponseType::Close);
    dialog.set_default_response(ResponseType::Close);
    dialog.run();
    dialog.close();
}

fn build_window(
    app: &Application,
    initial: Option<PathBuf>,
    open_files: &OpenFiles,
    restore: Option<draft::Draft>,
) {
    let (width, height) = geometry::read().unwrap_or((980, 760));
    let window = ApplicationWindow::builder()
        .application(app)
        .title("MarkCraft")
        .default_width(width)
        .default_height(height)
        .build();
    // В тайлинге Hyprland окно обязано ужиматься: 720 px минимума мешали
    // сузить окно и провоцировали «сплющивание» содержимого.
    window.set_size_request(280, 200);

    let manager = UserContentManager::new();
    manager.register_script_message_handler("ipc");

    let webview = WebView::builder().user_content_manager(&manager).build();

    // Безымянный черновик после восстановления продолжает жить под своим
    // прежним ключом, чтобы не плодить файлы.
    let draft_key = match &restore {
        Some(draft) if draft.path.is_none() => draft.key.clone(),
        _ => draft::untitled_key(),
    };
    // База страницы известна заранее по файлу из argv: тогда старт открывает
    // его без перезагрузки страницы (иначе белый кадр на каждый load_html).
    let initial_base = initial
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    let state = Rc::new(App {
        window: window.clone(),
        webview: webview.clone(),
        doc: RefCell::new(Doc::empty()),
        dirty: Cell::new(false),
        pending: Cell::new(false),
        recovered: Cell::new(false),
        asking: Cell::new(false),
        conflict: Cell::new(false),
        detached: Cell::new(false),
        draft_pending: Cell::new(false),
        draft_key: RefCell::new(draft_key),
        restore: RefCell::new(restore),
        initial: RefCell::new(initial),
        base_dir: RefCell::new(initial_base),
        alive: Cell::new(true),
        theme: RefCell::new(Theme::load()),
        monitors: RefCell::new(Vec::new()),
        app: app.clone(),
        open_files: open_files.clone(),
    });

    // Сигналы GTK держат слот, а не Rc<App>: иначе App держит окно и WebView,
    // WebView держит замыкание, замыкание держит App — и закрытое окно
    // остаётся в памяти до выхода из процесса. connect_destroy обнуляет слот.
    let slot: Rc<RefCell<Option<Rc<App>>>> = Rc::new(RefCell::new(Some(state.clone())));

    theme::apply_gtk(&state.theme.borrow());
    webview.set_background_color(&theme_rgba(&state.theme.borrow().background));

    let sender = slot.clone();
    manager.connect_script_message_received(Some("ipc"), move |_, result| {
        let Some(sender) = sender.borrow().clone() else {
            return;
        };
        let Some(value) = result.js_value() else {
            return;
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&value.to_str()) else {
            return;
        };
        let text = message["text"].as_str().unwrap_or_default();
        match message["type"].as_str().unwrap_or_default() {
            "dirty" => sender.set_text(text),
            "save" => {
                sender.set_text(text);
                sender.save();
            }
            "saveAs" => {
                sender.set_text(text);
                sender.save_as();
            }
            "open" => sender.open_dialog(),
            "paste" => {
                // Вставку берём из GTK-буфера: WebKit под Wayland вставку
                // по синтетическому Ctrl+V не делает, а буфер читается всегда.
                let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
                if let Some(text) = clipboard.wait_for_text() {
                    let payload = serde_json::json!({ "text": text.as_str() });
                    sender.webview.evaluate_javascript(
                        &format!("window.mc.insert({payload})"),
                        None,
                        None,
                        None::<&gtk::gio::Cancellable>,
                        |_| {},
                    );
                }
            }
            "zoom" => {
                let step = message["step"].as_i64().unwrap_or(0) as i32;
                sender.zoom(step);
            }
            "newWindow" => sender.new_window(),
            "help" => help(&sender.window),
            "copyHtml" => {
                let html = message["html"].as_str().unwrap_or_default();
                let text = message["text"].as_str().unwrap_or_default();
                copy_html(html, text);
            }
            "copyText" => {
                let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
                clipboard.set_text(text);
                // store(): иначе после закрытия окна буфер опустеет.
                clipboard.store();
            }
            "openUrl" => {
                let url = message["url"].as_str().unwrap_or_default();
                if !url.is_empty() {
                    sender.open_link(url);
                }
            }
            _ => {}
        }
    });

    let painter = slot.clone();
    webview.connect_load_changed(move |_, event| {
        if event == LoadEvent::Finished
            && let Some(app) = painter.borrow().clone()
        {
            app.start();
        }
    });

    let closer = slot.clone();
    window.connect_delete_event(move |window, _| {
        let Some(app) = closer.borrow().clone() else {
            return gtk::glib::Propagation::Proceed;
        };
        if !app.maybe_save() {
            return gtk::glib::Propagation::Stop;
        }
        let (width, height) = window.size();
        geometry::write(width, height);
        gtk::glib::Propagation::Proceed
    });

    state.watch_disk();

    // Смена темы в Omarchy: перекрашиваем без рестарта. Weak, а не Rc:
    // иначе монитор держит состояние, которое держит монитор.
    let repaint = Rc::downgrade(&state);
    *state.monitors.borrow_mut() = theme::watch(move || {
        if let Some(app) = repaint.upgrade()
            && app.alive.get()
        {
            app.reload_theme();
        }
    });

    // Относительные картинки должны находиться рядом с документом.
    // Для безымянного черновика базы нет — картинки покажутся плейсхолдером.
    let base = state.base_dir.borrow().as_deref().map(base_uri);

    // `initial` уже переехал в состояние; для реестра берём путь оттуда.
    let initial_path = state.initial.borrow().clone();
    if let Some(path) = initial_path {
        let key = path.canonicalize().unwrap_or(path);
        open_files.borrow_mut().push((key, window.clone()));
    }

    // Закрытое окно не должно оставаться в реестре и в памяти: слот
    // обнуляется, мониторы снимаются, App освобождается.
    let registry = open_files.clone();
    let live = slot.clone();
    window.connect_destroy(move |window| {
        if let Some(app) = live.borrow().clone() {
            app.alive.set(false);
            app.monitors.borrow_mut().clear();
        }
        *live.borrow_mut() = None;
        registry.borrow_mut().retain(|(_, w)| w != window);
    });

    window.add(&webview);
    let html = page_html(&state.theme.borrow());
    webview.load_html(&html, base.as_deref());
    window.show_all();
    // Новое окно должно не только появиться, но и получить фокус: иначе
    // первый клик по нему уходит на активацию окна, а не в редактор, и
    // выделение мышью сбрасывается.
    window.present();
    webview.grab_focus();
    let focus = webview.clone();
    window.connect_focus_in_event(move |_, _| {
        focus.grab_focus();
        gtk::glib::Propagation::Proceed
    });
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("markcraft [FILE]");
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("markcraft {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let files: Vec<PathBuf> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(PathBuf::from)
        .collect();

    // HANDLES_OPEN: GApplication сам передаёт файлы уже запущенному экземпляру
    // через сигнал `open`. Без флага второй запуск слал только `activate`,
    // и приложение открывало прежний файл вместо нового.
    let app = Application::builder()
        .application_id("app.markcraft.MarkCraft")
        .flags(gtk::gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    let open_files: OpenFiles = Rc::new(RefCell::new(Vec::new()));
    // Черновики прошлого запуска разбираются один раз: каждое окно берёт свой,
    // иначе второе окно забирает текст первого, а первое остаётся ни с чем.
    let leftover: Rc<RefCell<Vec<draft::Draft>>> = Rc::new(RefCell::new(draft::take_all()));

    let registry = open_files.clone();
    let pending = leftover.clone();
    app.connect_activate(move |app| {
        let drafts = std::mem::take(&mut *pending.borrow_mut());
        if drafts.is_empty() {
            build_window(app, None, &registry, None);
            return;
        }
        // Сколько было окон перед падением — столько и восстанавливаем.
        for draft in drafts {
            build_window(app, None, &registry, Some(draft));
        }
    });

    let registry = open_files.clone();
    let pending = leftover.clone();
    app.connect_open(move |app, files, _| {
        for file in files {
            let Some(path) = file.path() else { continue };
            let key = path.canonicalize().unwrap_or_else(|_| path.clone());

            // Тот же файл уже открыт — поднимаем его окно, а не второе.
            let existing = registry
                .borrow()
                .iter()
                .find(|(p, _)| *p == key)
                .map(|(_, w)| w.clone());
            if let Some(window) = existing {
                window.present();
                continue;
            }

            let draft = take_draft_for(&pending, &key);
            build_window(app, Some(path), &registry, draft);
        }
        // Черновики других документов не теряем: каждый получает своё окно.
        let rest = std::mem::take(&mut *pending.borrow_mut());
        for draft in rest {
            build_window(app, None, &registry, Some(draft));
        }
    });

    // Первый элемент — имя программы, как в argv: остальное GApplication
    // разбирает сам и решает, слать `open` или `activate`.
    let mut argv: Vec<String> = vec!["markcraft".to_owned()];
    argv.extend(files.iter().map(|p| p.to_string_lossy().into_owned()));
    app.run_with_args(&argv);
}

/// Черновик, сохранённый для этого файла. Остальные ждут своего окна.
fn take_draft_for(pending: &Rc<RefCell<Vec<draft::Draft>>>, key: &Path) -> Option<draft::Draft> {
    let mut pending = pending.borrow_mut();
    let index = pending.iter().position(|d| {
        d.path
            .as_ref()
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
            .as_deref()
            == Some(key)
    })?;
    Some(pending.remove(index))
}

#[cfg(test)]
mod link_tests {
    use super::*;
    use std::fs;

    #[test]
    fn base_uri_escapes_special_characters() {
        // `#` в имени каталога обрезал бы относительные картинки фрагментом.
        assert_eq!(
            base_uri(Path::new("/home/u/C# notes")),
            "file:///home/u/C%23%20notes/"
        );
        assert_eq!(base_uri(Path::new("/")), "file:///");
    }

    #[test]
    fn links_from_markdown_may_be_percent_encoded() {
        let dir = std::env::temp_dir().join(format!("markcraft-link-pct-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("My Doc.md"), "# doc\n").unwrap();
        fs::write(dir.join("C#.md"), "# sharp\n").unwrap();
        fs::write(dir.join("100%.md"), "# percent\n").unwrap();

        match link_target(Some(&dir), "My%20Doc.md") {
            Link::Open(path) => assert_eq!(path, dir.join("My Doc.md")),
            _ => panic!("%20 не превратился в пробел"),
        }
        assert!(matches!(link_target(Some(&dir), "C%23.md"), Link::Open(_)));
        assert!(matches!(
            link_target(Some(&dir), "100%25.md"),
            Link::Open(_)
        ));
        // Некорректное кодирование и не-UTF-8 не ломают путь: ищем как есть.
        assert_eq!(percent_decode("a%zzb"), None);
        assert_eq!(percent_decode("a%D0b"), None);
        assert!(matches!(
            link_target(Some(&dir), "a%zzb.md"),
            Link::Missing(_)
        ));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn relative_links_resolve_against_the_document() {
        let dir = std::env::temp_dir().join(format!("markcraft-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("docs/SPEC.md"), "# spec\n").unwrap();

        match link_target(Some(&dir), "docs/SPEC.md") {
            Link::Open(path) => assert_eq!(path, dir.join("docs/SPEC.md")),
            _ => panic!("относительная ссылка не нашла файл"),
        }
        assert!(matches!(
            link_target(Some(&dir), "docs/SPEC.md#r4"),
            Link::Open(_)
        ));
        assert!(matches!(link_target(Some(&dir), "docs"), Link::Open(_)));
        assert!(matches!(
            link_target(Some(&dir), "docs/missing.md"),
            Link::Missing(_)
        ));
        assert!(matches!(
            link_target(Some(&dir), "https://example.com"),
            Link::External
        ));
        assert!(matches!(link_target(Some(&dir), "#r4"), Link::External));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_text_documents_open_in_markcraft() {
        assert!(is_doc(Path::new("README.md")));
        assert!(is_doc(Path::new("SKILL.MD")));
        assert!(is_doc(Path::new("notes.txt")));
        assert!(!is_doc(Path::new("pic.png")));
        assert!(!is_doc(Path::new("src/main.rs")));
    }
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn first_paint_uses_theme_before_js() {
        let theme = Theme::default();
        let html = page_html(&theme);
        assert!(
            html.contains("<style id=\"mc-theme\">"),
            "в шаблоне нет места под тему"
        );
        assert!(
            !html.contains("/*__THEME__*/"),
            "палитра не подставилась в HTML"
        );
        assert!(
            html.contains(&theme.background),
            "фона темы нет в первом кадре"
        );
        assert!(html.contains("window.mcI18n"), "словарь потерялся");
    }

    #[test]
    fn same_directory_does_not_reload_page() {
        let page = Path::new("/home/u/docs");
        assert!(!page_reload_needed(
            Some(page),
            Path::new("/home/u/docs/a.md")
        ));
        assert!(page_reload_needed(
            Some(page),
            Path::new("/home/u/other/a.md")
        ));
        // Без базы (безымянное окно) первая загрузка файла ставит базу.
        assert!(page_reload_needed(None, Path::new("/home/u/a.md")));
    }
}
