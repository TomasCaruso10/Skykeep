//! The few words the backend says itself — alerts, their buttons, the tray's menu, the account's
//! notices — in the language the window speaks.
//!
//! The window keeps its choice in its own storage, which this side cannot read: it says which
//! language it is in each time it starts and whenever it changes (`language_set`), and that is
//! kept in the library, so an alert rung with no window open since a restart is in it too.
//! Until a window has said, the computer's own language is used, matched as the window matches
//! it (src/lib/i18n.ts `systemLanguage`). Every alert and menu item was English before, whatever
//! the window spoke.
//!
//! Each word carries all seven languages in one place, so none can be missing one; the test
//! checks every translation keeps its placeholders.

use std::sync::atomic::{AtomicU8, Ordering};

/// Where the window's language is kept in the library: a tag from src/lib/i18n.ts' LOCALES.
pub const LANGUAGE: &str = "settings.language";

/// The languages the window speaks, in src/lib/i18n.ts' order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    De,
    ZhCn,
    Id,
    Fr,
    ZhTw,
    Es,
}

impl Lang {
    const ALL: [Lang; 7] = [
        Lang::En,
        Lang::De,
        Lang::ZhCn,
        Lang::Id,
        Lang::Fr,
        Lang::ZhTw,
        Lang::Es,
    ];

    /// The window's language for a BCP 47 or POSIX tag ("de", "zh-Hant-HK", "fr_CA.UTF-8"),
    /// matched as the window matches the system's: the whole tag, then Traditional Chinese
    /// by script or region, then the language alone; `None` for one it does not speak.
    pub fn of(tag: &str) -> Option<Lang> {
        let tag = tag.split(['.', '@']).next()?.replace('_', "-");
        let lower = tag.to_ascii_lowercase();
        let exact = match lower.as_str() {
            "zh-cn" => Some(Lang::ZhCn),
            "zh-tw" => Some(Lang::ZhTw),
            _ => None,
        };
        if exact.is_some() {
            return exact;
        }
        let mut parts = lower.split('-');
        let base = parts.next()?;
        let rest: Vec<&str> = parts.collect();
        match base {
            "en" => Some(Lang::En),
            "de" => Some(Lang::De),
            "fr" => Some(Lang::Fr),
            "id" | "in" => Some(Lang::Id),
            "es" => Some(Lang::Es),
            "zh" if rest
                .first()
                .is_some_and(|r| matches!(*r, "hant" | "tw" | "hk" | "mo")) =>
            {
                Some(Lang::ZhTw)
            }
            "zh" => Some(Lang::ZhCn),
            _ => None,
        }
    }

    fn index(self) -> usize {
        Lang::ALL.iter().position(|l| *l == self).unwrap_or(0)
    }
}

/// The language now: what the window said last, else the computer's.
static CHOSEN: AtomicU8 = AtomicU8::new(u8::MAX);

/// Take the language the library keeps, or the computer's where none is kept yet.
pub fn load(library: &quince_core::Library) {
    let kept = library.state(LANGUAGE).ok().flatten();
    let lang = kept.as_deref().and_then(Lang::of).unwrap_or_else(system);
    set(lang);
}

pub fn set(lang: Lang) {
    // Lang::ALL has seven entries: the index always fits.
    CHOSEN.store(u8::try_from(lang.index()).unwrap_or(0), Ordering::Relaxed);
}

pub fn now() -> Lang {
    match CHOSEN.load(Ordering::Relaxed) {
        u8::MAX => system(),
        i => Lang::ALL.get(usize::from(i)).copied().unwrap_or(Lang::En),
    }
}

/// The computer's language, as the C library or Windows names it.
fn system() -> Lang {
    system_tags()
        .iter()
        .find_map(|t| Lang::of(t))
        .unwrap_or(Lang::En)
}

#[cfg(not(windows))]
fn system_tags() -> Vec<String> {
    // As gettext reads them: LANGUAGE's list first, then LC_ALL, LC_MESSAGES, LANG.
    let mut tags: Vec<String> = std::env::var("LANGUAGE")
        .unwrap_or_default()
        .split(':')
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                tags.push(v);
                break;
            }
        }
    }
    tags
}

#[cfg(windows)]
fn system_tags() -> Vec<String> {
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    let mut name = [0u16; 85];
    // SAFETY: the buffer is LOCALE_NAME_MAX_LENGTH (85) wide, as the call requires, and lives
    // for the call.
    let len = unsafe { GetUserDefaultLocaleName(&mut name) };
    let len = usize::try_from(len).unwrap_or(0).saturating_sub(1);
    vec![String::from_utf16_lossy(&name[..len.min(name.len())])]
}

/// Two sentences one after the other: Chinese puts no space between them.
pub fn sentences(first: &str, second: &str) -> String {
    match now() {
        Lang::ZhCn | Lang::ZhTw => format!("{first}{second}"),
        _ => format!("{first} {second}"),
    }
}

/// One thing said, in each language, in `Lang::ALL`'s order.
pub struct Word([&'static str; 7]);

impl Word {
    pub fn get(&self) -> &'static str {
        self.in_lang(now())
    }

    pub fn in_lang(&self, lang: Lang) -> &'static str {
        self.0[lang.index()]
    }
}

macro_rules! words {
    ($($name:ident = [$en:expr, $de:expr, $zh_cn:expr, $id:expr, $fr:expr, $zh_tw:expr, $es:expr];)*) => {
        $(pub const $name: Word = Word([$en, $de, $zh_cn, $id, $fr, $zh_tw, $es]);)*
        #[cfg(test)]
        const EVERY: &[(&str, &Word)] = &[$((stringify!($name), &$name)),*];
    };
}

// The labels match the window's own (src/locales: reminders.markCompleted, quick.openSkykeep,
// sidebar names) and Apple's own words in each language where Apple has them.
words! {
    OPEN = ["Open", "Öffnen", "打开", "Buka", "Ouvrir", "打開", "Abrir"];
    // A one-time code from the iPhone, copied (and the notification cleared there): the code itself
    // in the button, so it can be read before it is pressed.
    COPY_CODE = ["Copy {code}", "{code} kopieren", "复制 {code}", "Salin {code}", "Copier {code}", "拷貝 {code}", "Copiar {code}"];
    // Files sent from the iPhone through iCloud Drive, saved here (phone_inbox.rs).
    SAVED_TO_DOWNLOADS = ["Saved to Downloads", "In „Downloads“ gesichert", "已存储到“下载”", "Disimpan ke Unduhan", "Enregistré dans Téléchargements", "已儲存到「下載項目」", "Guardado en Descargas"];
    SHOW_IN_FOLDER = ["Show in Folder", "Im Ordner zeigen", "在文件夹中显示", "Tampilkan di Folder", "Afficher dans le dossier", "在檔案夾中顯示", "Mostrar en la carpeta"];
    N_FILES = ["{n} files", "{n} Dateien", "{n} 个文件", "{n} file", "{n} fichiers", "{n} 個檔案", "{n} archivos"];
    MARK_COMPLETED = ["Mark as Completed", "Als erledigt markieren", "标记为已完成", "Tandai sebagai Selesai", "Marquer comme terminé", "標示為已完成", "Marcar como completado"];
    REMIND_HOUR = ["Remind Me in 1 Hour", "In 1 Stunde erinnern", "1 小时后提醒我", "Ingatkan dalam 1 Jam", "Me le rappeler dans 1 heure", "1 小時後提醒我", "Recordármelo en 1 hora"];
    REMIND_TOMORROW = ["Remind Me Tomorrow", "Morgen erinnern", "明天提醒我", "Ingatkan Besok", "Me le rappeler demain", "明天提醒我", "Recordármelo mañana"];
    TODAY = ["Today", "Heute", "今天", "Hari ini", "Aujourd’hui", "今天", "Hoy"];
    TOMORROW = ["Tomorrow", "Morgen", "明天", "Besok", "Demain", "明天", "Mañana"];
    IN_DAYS = ["In {n} days", "In {n} Tagen", "{n} 天后", "Dalam {n} hari", "Dans {n} jours", "{n} 天後", "En {n} días"];
    IN_DAY = ["In 1 day", "In 1 Tag", "1 天后", "Dalam 1 hari", "Dans 1 jour", "1 天後", "En 1 día"];
    NOW = ["Now", "Jetzt", "现在", "Sekarang", "Maintenant", "現在", "Ahora"];
    IN_MINUTE = ["In 1 minute", "In 1 Minute", "1 分钟后", "Dalam 1 menit", "Dans 1 minute", "1 分鐘後", "En 1 minuto"];
    IN_MINUTES = ["In {n} minutes", "In {n} Minuten", "{n} 分钟后", "Dalam {n} menit", "Dans {n} minutes", "{n} 分鐘後", "En {n} minutos"];
    IN_HOUR = ["In 1 hour", "In 1 Stunde", "1 小时后", "Dalam 1 jam", "Dans 1 heure", "1 小時後", "En 1 hora"];
    IN_HOURS = ["In {n} hours", "In {n} Stunden", "{n} 小时后", "Dalam {n} jam", "Dans {n} heures", "{n} 小時後", "En {n} horas"];
    STARTED_MINUTE = ["Started 1 minute ago", "Vor 1 Minute begonnen", "1 分钟前开始", "Dimulai 1 menit lalu", "Commencé il y a 1 minute", "1 分鐘前開始", "Empezó hace 1 minuto"];
    STARTED_MINUTES = ["Started {n} minutes ago", "Vor {n} Minuten begonnen", "{n} 分钟前开始", "Dimulai {n} menit lalu", "Commencé il y a {n} minutes", "{n} 分鐘前開始", "Empezó hace {n} minutos"];
    NOTES = ["Notes", "Notizen", "备忘录", "Catatan", "Notes", "備忘錄", "Notas"];
    REMINDERS = ["Reminders", "Erinnerungen", "提醒事项", "Pengingat", "Rappels", "提醒事項", "Recordatorios"];
    CALENDAR = ["Calendar", "Kalender", "日历", "Kalender", "Calendrier", "行事曆", "Calendario"];
    CONTACTS = ["Contacts", "Kontakte", "通讯录", "Kontak", "Contacts", "聯絡人", "Contactos"];
    DRIVE = ["Drive", "Drive", "云盘", "Drive", "Drive", "雲碟", "Drive"];
    PHOTOS = ["Photos", "Fotos", "照片", "Foto", "Photos", "照片", "Fotos"];
    ALLOW = ["Allow", "Erlauben", "允许", "Izinkan", "Autoriser", "允許", "Permitir"];
    DENY = ["Deny", "Ablehnen", "拒绝", "Tolak", "Refuser", "拒絕", "Denegar"];
    REVIEW = ["Review", "Prüfen", "查看", "Tinjau", "Examiner", "查看", "Revisar"];
    ASKS_TO_CHANGE = ["{name} wants to change {service}", "{name} möchte {service} ändern", "{name} 想要更改{service}", "{name} ingin mengubah {service}", "{name} souhaite modifier {service}", "{name} 想要更改{service}", "{name} quiere cambiar {service}"];
    CONNECTION_PAUSED = ["{name} is paused", "{name} ist pausiert", "{name} 已暂停", "{name} dijeda", "{name} est en pause", "{name} 已暫停", "{name} está en pausa"];
    PAUSED_FOR_LIMIT = ["It made more than {n} changes, or too many requests that were turned down, in 10 minutes. Check Activity in Settings › Connections, then resume it.", "Mehr als {n} Änderungen oder zu viele abgelehnte Anfragen in 10 Minuten. Prüfe die Aktivität unter Einstellungen › Verbindungen und setze dann fort.", "它在 10 分钟内做了超过 {n} 项更改，或有太多请求被拒绝。请在“设置 › 连接”中查看活动，然后继续。", "Ada lebih dari {n} perubahan, atau terlalu banyak permintaan yang ditolak, dalam 10 menit. Periksa Aktivitas di Pengaturan › Koneksi, lalu lanjutkan.", "Plus de {n} modifications, ou trop de demandes refusées, en 10 minutes. Vérifiez l’activité dans Réglages › Connexions, puis reprenez.", "它在 10 分鐘內做了超過 {n} 項更改，或有太多請求被拒絕。請在「設定 › 連線」中查看活動，然後繼續。", "Hizo más de {n} cambios, o demasiadas solicitudes rechazadas, en 10 minutos. Revisa la actividad en Ajustes › Conexiones y luego reanúdala."];
    PAUSED_FOR_UNUSED = ["It wasn’t used for 3 months. Resume it in Settings › Connections if you still use it.", "Sie wurde 3 Monate nicht genutzt. Setze sie unter Einstellungen › Verbindungen fort, wenn du sie noch brauchst.", "它已 3 个月未使用。如仍需使用，请在“设置 › 连接”中继续。", "Tidak digunakan selama 3 bulan. Lanjutkan di Pengaturan › Koneksi jika masih Anda gunakan.", "Inutilisée depuis 3 mois. Reprenez-la dans Réglages › Connexions si vous l’utilisez encore.", "它已 3 個月未使用。如仍需使用，請在「設定 › 連線」中繼續。", "No se usó en 3 meses. Reanúdala en Ajustes › Conexiones si todavía la usas."];
    OPEN_SKYKEEP = ["Open Skykeep", "Skykeep öffnen", "打开 Skykeep", "Buka Skykeep", "Ouvrir Skykeep", "打開 Skykeep", "Abrir Skykeep"];
    QUIT_SKYKEEP = ["Quit Skykeep", "Skykeep beenden", "退出 Skykeep", "Keluar dari Skykeep", "Quitter Skykeep", "結束 Skykeep", "Salir de Skykeep"];
    STILL_HERE = ["Your copy on this computer is still here.", "Deine Kopie auf diesem Computer bleibt erhalten.", "此电脑上的副本仍然保留。", "Salinan Anda di komputer ini masih ada.", "Votre copie sur cet ordinateur est toujours là.", "此電腦上的副本仍然保留。", "Tu copia en este ordenador sigue aquí."];
    SIGN_IN_AGAIN = ["Sign in again to keep syncing", "Erneut anmelden, um weiter zu synchronisieren", "重新登录以继续同步", "Masuk lagi agar tetap sinkron", "Reconnectez-vous pour continuer la synchronisation", "重新登入以繼續同步", "Vuelve a iniciar sesión para seguir sincronizando"];
    GET_A_CODE = ["Open Skykeep to get a code from Apple.", "Öffne Skykeep, um einen Code von Apple zu erhalten.", "打开 Skykeep 以获取 Apple 发送的验证码。", "Buka Skykeep untuk mendapatkan kode dari Apple.", "Ouvrez Skykeep pour obtenir un code d’Apple.", "打開 Skykeep 以取得 Apple 傳送的驗證碼。", "Abre Skykeep para obtener un código de Apple."];
    SIGN_IN_TO_KEEP = ["Sign in to keep iCloud up to date", "Anmelden, um iCloud aktuell zu halten", "登录以保持 iCloud 为最新", "Masuk agar iCloud tetap terbaru", "Connectez-vous pour garder iCloud à jour", "登入以保持 iCloud 為最新", "Inicia sesión para mantener iCloud al día"];
    SIGNED_OUT = ["Apple signed Skykeep out.", "Apple hat Skykeep abgemeldet.", "Apple 已将 Skykeep 退出登录。", "Apple mengeluarkan Skykeep.", "Apple a déconnecté Skykeep.", "Apple 已將 Skykeep 登出。", "Apple ha cerrado la sesión de Skykeep."];
    AGREE_TERMS = ["Agree to Apple's new iCloud terms", "Den neuen iCloud-Bedingungen von Apple zustimmen", "同意 Apple 的新 iCloud 条款", "Setujui ketentuan iCloud baru dari Apple", "Acceptez les nouvelles conditions d’iCloud d’Apple", "同意 Apple 的新 iCloud 條款", "Acepta las nuevas condiciones de iCloud"];
    AGREE_AT_ICLOUD = ["Sign in at icloud.com and agree to them.", "Melde dich bei icloud.com an und stimme ihnen zu.", "登录 icloud.com 并同意这些条款。", "Masuk di icloud.com dan setujui ketentuannya.", "Connectez-vous sur icloud.com et acceptez-les.", "登入 icloud.com 並同意這些條款。", "Inicia sesión en icloud.com y acéptalas."];
    FINISH_SETUP = ["Finish setting up iCloud", "iCloud fertig einrichten", "完成 iCloud 设置", "Selesaikan penyiapan iCloud", "Terminez la configuration d’iCloud", "完成 iCloud 設定", "Termina de configurar iCloud"];
    FINISH_AT_ICLOUD = ["Sign in at icloud.com to finish.", "Melde dich bei icloud.com an, um fertig zu werden.", "登录 icloud.com 以完成设置。", "Masuk di icloud.com untuk menyelesaikan.", "Connectez-vous sur icloud.com pour terminer.", "登入 icloud.com 以完成設定。", "Inicia sesión en icloud.com para terminar."];
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every word is said in every language, none left empty, each keeping the placeholders
    /// English has — the backend's half of .uiverify's locale parity check.
    #[test]
    fn every_word_is_in_every_language_with_its_placeholders() {
        for (name, word) in EVERY {
            let holes = |s: &str| s.matches("{n}").count();
            for lang in Lang::ALL {
                let said = word.in_lang(lang);
                assert!(!said.trim().is_empty(), "{name} in {lang:?}");
                assert_eq!(
                    holes(said),
                    holes(word.in_lang(Lang::En)),
                    "{name} in {lang:?} keeps {{n}}"
                );
            }
        }
    }

    /// The computer's language is matched as the window matches it.
    #[test]
    fn a_language_is_matched_as_the_window_matches_it() {
        assert_eq!(Lang::of("de_DE.UTF-8"), Some(Lang::De));
        assert_eq!(Lang::of("fr-CA"), Some(Lang::Fr));
        assert_eq!(Lang::of("zh-CN"), Some(Lang::ZhCn));
        assert_eq!(Lang::of("zh_TW.UTF-8"), Some(Lang::ZhTw));
        assert_eq!(Lang::of("zh-Hant-HK"), Some(Lang::ZhTw));
        assert_eq!(Lang::of("zh-Hans-SG"), Some(Lang::ZhCn));
        assert_eq!(Lang::of("id"), Some(Lang::Id));
        assert_eq!(Lang::of("en_IN.UTF-8"), Some(Lang::En));
        assert_eq!(Lang::of("es_ES.UTF-8"), Some(Lang::Es));
        assert_eq!(Lang::of("es-419"), Some(Lang::Es));
        assert_eq!(Lang::of("C"), None);
        assert_eq!(Lang::of("ja_JP"), None);
    }

    #[test]
    fn a_word_is_said_in_the_language_chosen() {
        assert_eq!(MARK_COMPLETED.in_lang(Lang::De), "Als erledigt markieren");
        assert_eq!(
            IN_MINUTES.in_lang(Lang::Fr).replace("{n}", "15"),
            "Dans 15 minutes"
        );
        assert_eq!(
            IN_MINUTES.in_lang(Lang::Es).replace("{n}", "15"),
            "En 15 minutos"
        );
    }
}
