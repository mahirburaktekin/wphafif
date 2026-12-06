//! Emoji picker (issue #26): the "☺" button in the message box and the "+"
//! of the reaction bar open it. Emoji come from the `emojis` crate (Unicode
//! CLDR order and groups); Turkish search words for the common ones are
//! below, English names and `:shortcodes:` match too.
//!
//! Only one category, or one search result, is in the model at a time, in
//! rows of [`COLS`] that the panel's ListView draws as they scroll into
//! view; the model is emptied when the panel closes.
//!
//! Drawing: the panel names the platform's colour emoji font (Segoe UI
//! Emoji on Windows) instead of relying on font fallback, which can pick a
//! font without the glyph and show an empty box. Emoji newer than the
//! system font knows are left out, and so are flags on Windows, whose
//! emoji font has none (they would show as two letters).

use std::rc::Rc;
use std::sync::Arc;

use emojis::{Emoji, Group, UnicodeVersion};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::ui::Shared;
use crate::{AppWindow, EmojiRow, EmojiState};

/// Emoji in one row of the panel.
pub const COLS: usize = 8;
/// Recently used emoji kept (four rows).
pub const RECENT: usize = 32;

const GROUPS: [(Group, &str); 9] = [
    (Group::SmileysAndEmotion, "😀"),
    (Group::PeopleAndBody, "👋"),
    (Group::AnimalsAndNature, "🐶"),
    (Group::FoodAndDrink, "🍔"),
    (Group::TravelAndPlaces, "✈️"),
    (Group::Activities, "⚽"),
    (Group::Objects, "💡"),
    (Group::Symbols, "❤️"),
    (Group::Flags, "🏁"),
];

/// The colour emoji font of this system.
pub fn font() -> &'static str {
    if cfg!(windows) {
        "Segoe UI Emoji"
    } else if cfg!(target_os = "macos") {
        "Apple Color Emoji"
    } else {
        "Noto Color Emoji"
    }
}

/// Newest emoji the system font draws. Windows 11 has Emoji 15; Windows 10
/// stopped at 12 (newer ones would be empty boxes there).
fn newest() -> UnicodeVersion {
    #[cfg(windows)]
    {
        let build = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
            .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
            .and_then(|k| k.get_value::<String, _>("CurrentBuildNumber"))
            .ok()
            .and_then(|b| b.parse::<u32>().ok())
            .unwrap_or(0);
        if build < 22000 {
            return UnicodeVersion::new(12, 0);
        }
        UnicodeVersion::new(15, 0)
    }
    #[cfg(not(windows))]
    UnicodeVersion::new(15, 0)
}

fn shown(e: &Emoji, newest: UnicodeVersion) -> bool {
    e.unicode_version() <= newest && !(cfg!(windows) && e.group() == Group::Flags)
}

/// Category tabs: recent first, then the groups this system can draw.
pub fn tabs() -> Vec<&'static str> {
    let mut t = vec!["🕘"];
    t.extend(GROUPS.iter().filter(|(g, _)| !(cfg!(windows) && *g == Group::Flags)).map(|(_, icon)| *icon));
    t
}

/// Emoji of tab `tab` (0 = recent).
pub fn category(tab: usize, recent: &[String]) -> Vec<String> {
    if tab == 0 {
        return recent.to_vec();
    }
    let newest = newest();
    let groups: Vec<Group> = GROUPS.iter().map(|(g, _)| *g).filter(|g| !(cfg!(windows) && *g == Group::Flags)).collect();
    let Some(group) = groups.get(tab - 1) else { return Vec::new() };
    group.emojis().filter(|e| shown(e, newest)).map(|e| e.as_str().to_string()).collect()
}

/// Lower case without Turkish marks, so "gul", "GÜL" and "gül" all match.
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            'İ' | 'I' | 'ı' => vec!['i'],
            'Ğ' | 'ğ' => vec!['g'],
            'Ş' | 'ş' => vec!['s'],
            'Ç' | 'ç' => vec!['c'],
            'Ö' | 'ö' => vec!['o'],
            'Ü' | 'ü' => vec!['u'],
            'Â' | 'â' => vec!['a'],
            c => c.to_lowercase().collect(),
        })
        .collect()
}

/// Emoji whose Turkish words, English name or shortcodes start with every
/// word of `query`. Turkish matches come first.
pub fn search(query: &str) -> Vec<String> {
    let words: Vec<String> = fold(query).split_whitespace().map(|w| w.trim_matches(':').to_string()).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let hit = |hay: &str| words.iter().all(|w| hay.split(|c: char| !c.is_alphanumeric()).any(|h| h.starts_with(w.as_str())));
    let newest = newest();
    let mut out: Vec<String> = Vec::new();
    for line in TURKISH.lines() {
        let Some((e, kw)) = line.trim().split_once(' ') else { continue };
        if hit(&fold(kw)) && emojis::get(e).is_some_and(|x| shown(x, newest)) && !out.iter().any(|o| o == e) {
            out.push(e.to_string());
        }
    }
    for e in emojis::iter().filter(|e| shown(e, newest)) {
        let hay = fold(&format!("{} {}", e.name(), e.shortcodes().collect::<Vec<_>>().join(" ")));
        if hit(&hay) && !out.iter().any(|o| o == e.as_str()) {
            out.push(e.as_str().to_string());
        }
    }
    out
}

/// `recent` with `e` moved to the front, at most [`RECENT`] long.
pub fn remember(recent: &mut Vec<String>, e: &str) {
    recent.retain(|r| r != e);
    recent.insert(0, e.to_string());
    recent.truncate(RECENT);
}

fn rows(list: Vec<String>) -> ModelRc<EmojiRow> {
    let rows: Vec<EmojiRow> = list
        .chunks(COLS)
        .map(|c| EmojiRow { cells: ModelRc::new(VecModel::from(c.iter().map(SharedString::from).collect::<Vec<_>>())) })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn show(app: &AppWindow, tab: i32) {
    let g = app.global::<EmojiState>();
    let recent = crate::settings::get().recent_emoji;
    // An empty recent tab opens on the smileys instead.
    let tab = if tab == 0 && recent.is_empty() { 1 } else { tab.max(0) };
    g.set_category(tab);
    g.set_rows(rows(category(tab as usize, &recent)));
}

pub fn install(app: &AppWindow, _shared: &Arc<Shared>) {
    let g = app.global::<EmojiState>();
    g.set_font(font().into());
    g.set_tabs(ModelRc::new(VecModel::from(tabs().into_iter().map(SharedString::from).collect::<Vec<_>>())));
    let weak = app.as_weak();
    g.on_opened(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<EmojiState>().set_query("".into());
            show(&app, 0);
        }
    });
    let weak = app.as_weak();
    g.on_show(move |tab| {
        if let Some(app) = weak.upgrade() {
            app.global::<EmojiState>().set_query("".into());
            show(&app, tab);
        }
    });
    let weak = app.as_weak();
    g.on_search(move |q| {
        let Some(app) = weak.upgrade() else { return };
        if q.trim().is_empty() {
            let tab = app.global::<EmojiState>().get_category();
            show(&app, tab);
        } else {
            app.global::<EmojiState>().set_rows(rows(search(&q)));
        }
    });
    g.on_used(move |e| {
        crate::settings::update(|s| remember(&mut s.recent_emoji, &e));
    });
    let weak = app.as_weak();
    g.on_closed(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<EmojiState>().set_rows(ModelRc::new(Rc::new(VecModel::<EmojiRow>::default())));
        }
    });
}

/// Turkish search words: an emoji, then its words.
const TURKISH: &str = "\
😀 gülen yüz mutlu gülümseme sırıtma
😃 gülen mutlu sevinç
😄 gülen mutlu neşeli
😁 sırıtan diş gülen
😆 kahkaha gülme
😅 terli gülme rahatlama ter
🤣 yerlere yatma kahkaha gülme
😂 sevinç gözyaşı gülme kahkaha ağlayarak
🙂 hafif gülümseme
🙃 ters yüz
😉 göz kırpma
😊 utangaç gülümseme mutlu
😇 melek masum hale
🥰 aşık kalpler sevgi
😍 kalp göz aşık bayılma
🤩 yıldız göz hayran
😘 öpücük öpme
😗 öpme
😋 lezzetli yemek dil
😛 dil çıkarma
😜 göz kırpan dil şaka
🤪 çılgın deli
😝 dil gözler kapalı
🤑 para zengin
🤗 sarılma kucaklama
🤭 eli ağızda kıkırdama
🤫 sus sessiz
🤔 düşünen düşünme acaba hmm
🤐 fermuar ağız sus
🤨 kaşı kalkık şüphe
😐 nötr ifadesiz
😑 ifadesiz
😶 ağızsız sessiz
😏 sinsi sırıtma
😒 hoşnutsuz memnuniyetsiz
🙄 göz devirme bıkkın
😬 dişleri sıkma gerginlik
😌 rahatlamış huzur
😔 dalgın üzgün
😪 uykulu
🤤 salya ağzı sulanma
😴 uyuyan uyku
😷 maske hasta
🤒 ateş hasta termometre
🤕 yaralı bandaj
🤢 mide bulantısı iğrenç
🤮 kusma
🥵 sıcak terleme
🥶 soğuk donma üşüme
😵 başı dönen sersem
🤯 beyni patlayan şok
🤠 kovboy
🥳 parti kutlama doğum günü
😎 güneş gözlüğü havalı
🤓 inek gözlük
🧐 monokl inceleme
😕 şaşkın
😟 endişeli
🙁 hafif üzgün
☹️ üzgün
😮 şaşırmış ağzı açık
😯 sessiz şaşkın
😲 hayret şaşkın
😳 utanmış kızarma
🥺 yalvaran gözler rica
😦 kaşları çatık
😧 ıstırap
😨 korkmuş
😰 kaygılı terli
😥 hayal kırıklığı
😢 ağlayan üzgün gözyaşı
😭 hıçkıra ağlayan ağlama
😱 korku çığlık
😖 şaşkın acı
😣 azimli
😞 hayal kırıklığı üzgün
😓 soğuk ter
😩 yorgun bitkin
😫 bıkkın yorgun
🥱 esneme uykulu
😤 burnundan soluyan sinir
😡 kızgın öfke sinirli
😠 kızgın sinirli
🤬 küfür öfke
😈 şeytan gülen
👿 şeytan kızgın
💀 kafatası ölüm öldüm
☠️ kafatası
💩 kaka
🤡 palyaço
👻 hayalet
👽 uzaylı
🤖 robot
😺 kedi gülen
❤️ kalp aşk sevgi kırmızı
🧡 turuncu kalp
💛 sarı kalp
💚 yeşil kalp
💙 mavi kalp
💜 mor kalp
🖤 siyah kalp
🤍 beyaz kalp
🤎 kahverengi kalp
💔 kırık kalp
❤️‍🔥 yanan kalp
💕 iki kalp
💞 dönen kalpler
💓 atan kalp
💗 büyüyen kalp
💖 parlayan kalp
💘 ok kalp
💝 hediye kalp
💯 yüz puan tam
💢 öfke sembolü
💥 çarpışma patlama
💫 baş dönmesi yıldız
💦 ter damla su
💨 hızlı koşma rüzgar
💬 konuşma balonu mesaj
💤 uyku zzz
👋 el sallama merhaba selam
🤚 kalkık el
✋ el dur
🖖 vulkan selam
👌 tamam ok
🤌 italyan el
🤏 azıcık
✌️ zafer barış
🤞 parmak çarpraz şans
🤟 seni seviyorum
🤘 rock metal
🤙 ara beni telefon
👈 sol işaret
👉 sağ işaret
👆 yukarı işaret
👇 aşağı işaret
☝️ işaret parmağı
👍 beğen başparmak tamam onay iyi
👎 beğenmedim kötü başparmak aşağı
✊ yumruk
👊 yumruk vuruş
👏 alkış tebrik
🙌 eller havada yaşasın kutlama
👐 açık eller
🤲 dua avuç
🤝 tokalaşma anlaşma
🙏 dua lütfen teşekkür rica yalvarma
✍️ yazan el
💅 oje
💪 kas güç güçlü pazı
🧠 beyin akıl
👀 gözler bakma
👁️ göz
👅 dil
👄 ağız dudak
💋 öpücük ruj
👶 bebek
🧒 çocuk
👦 erkek çocuk oğlan
👧 kız çocuk
👨 adam erkek
👩 kadın
👴 dede yaşlı adam
👵 nine babaanne anneanne yaşlı kadın
🙋 el kaldıran
🤷 omuz silken bilmiyorum
🤦 alnına vuran facepalm
🙅 hayır yasak
🙆 tamam
💁 bilgi
🙇 eğilen özür
👮 polis
👷 inşaat işçisi
💂 muhafız
🕵️ dedektif
👨‍⚕️ doktor erkek
👩‍⚕️ doktor kadın
👨‍🎓 öğrenci mezun
👩‍🏫 öğretmen kadın
👨‍🍳 aşçı
👨‍💻 programcı bilgisayar yazılımcı
🧑‍🚀 astronot
👰 gelin düğün
🤵 damat
🤰 hamile
🎅 noel baba yılbaşı
🧕 başörtülü
🚶 yürüyen
🏃 koşan koşu
💃 dans eden kadın
🕺 dans eden adam
👪 aile
💑 çift aşk
🐶 köpek
🐱 kedi
🐭 fare
🐹 hamster
🐰 tavşan
🦊 tilki
🐻 ayı
🐼 panda
🐨 koala
🐯 kaplan
🦁 aslan
🐮 inek
🐷 domuz
🐸 kurbağa
🐵 maymun
🙈 görmedim maymun
🙉 duymadım maymun
🙊 söylemedim maymun
🐔 tavuk
🐧 penguen
🐦 kuş
🦅 kartal
🦉 baykuş
🐴 at
🦄 tek boynuzlu at
🐝 arı
🦋 kelebek
🐌 salyangoz
🐞 uğur böceği
🐢 kaplumbağa
🐍 yılan
🐙 ahtapot
🐟 balık
🐬 yunus
🐳 balina
🦈 köpekbalığı
🌸 kiraz çiçeği
🌹 gül çiçek
🌷 lale
🌻 ayçiçeği
💐 buket çiçek
🌲 çam ağaç
🌳 ağaç
🌵 kaktüs
🍀 dört yapraklı yonca şans
🍁 akçaağaç yaprağı sonbahar
🌞 güneş
🌙 ay hilal
⭐ yıldız
🌟 parlayan yıldız
✨ parıltı ışıltı
⚡ yıldırım şimşek elektrik
🔥 ateş yangın harika
🌈 gökkuşağı
☀️ güneş güneşli
☁️ bulut bulutlu
🌧️ yağmur
⛄ kardan adam
❄️ kar tanesi
🌊 dalga deniz
🍎 elma
🍐 armut
🍊 portakal mandalina
🍋 limon
🍌 muz
🍉 karpuz
🍇 üzüm
🍓 çilek
🍒 kiraz
🍑 şeftali
🍍 ananas
🥝 kivi
🍅 domates
🍆 patlıcan
🥑 avokado
🥒 salatalık
🌶️ acı biber
🌽 mısır
🥕 havuç
🥔 patates
🍞 ekmek
🧀 peynir
🥚 yumurta
🍳 yumurta tava kahvaltı
🥓 pastırma
🍔 hamburger
🍟 patates kızartması
🍕 pizza
🌭 sosisli
🥙 döner dürüm
🌮 tako
🍝 makarna spagetti
🍜 çorba erişte
🍲 tencere yemek
🍣 suşi
🍚 pilav pirinç
🍰 pasta dilim
🎂 doğum günü pastası
🧁 kek
🍩 donut
🍪 kurabiye
🍫 çikolata
🍬 şeker
🍭 lolipop
🍯 bal
🍦 dondurma
☕ kahve çay sıcak içecek
🍵 çay
🧃 meyve suyu
🥛 süt
🍺 bira
🍻 şerefe bira
🍷 şarap
🥂 kadeh şerefe kutlama
🍾 şampanya
⚽ futbol top
🏀 basketbol
🏐 voleybol
🎾 tenis
🏆 kupa şampiyon
🥇 altın madalya birinci
🎮 oyun konsol
🎲 zar
🎯 hedef
🎸 gitar
🎹 piyano
🎤 mikrofon şarkı
🎧 kulaklık müzik
🎬 film klaket
🎨 resim boya sanat
🎉 kutlama parti konfeti tebrik
🎊 konfeti
🎈 balon
🎁 hediye
🎄 yılbaşı ağacı
🎆 havai fişek
🏠 ev
🏡 bahçeli ev
🏢 ofis bina
🏥 hastane
🏫 okul
🕌 cami
⛪ kilise
🚗 araba otomobil
🚕 taksi
🚌 otobüs
🚑 ambulans
🚓 polis arabası
🚲 bisiklet
🏍️ motosiklet
✈️ uçak yolculuk
🚀 roket uzay
🚢 gemi
⛵ yelkenli
🚆 tren
🗺️ harita
🏖️ plaj tatil kumsal
⛰️ dağ
🌍 dünya
⌛ kum saati zaman
⏰ çalar saat alarm
⌚ kol saati
📱 telefon cep
💻 bilgisayar laptop
⌨️ klavye
🖥️ masaüstü bilgisayar
📷 fotoğraf makinesi kamera
📺 televizyon
💡 ampul fikir
🔦 el feneri
📚 kitaplar ders
📖 kitap açık
📝 not yazma
✏️ kalem
📌 raptiye işaret
📎 ataş
✂️ makas
📅 takvim tarih
📞 telefon ahize
🔋 pil batarya
🔌 fiş priz
💰 para çanta
💵 dolar para
💳 kredi kartı
💎 elmas pırlanta
🔑 anahtar
🔒 kilit kilitli
🔨 çekiç
🛠️ alet tamir
💊 ilaç hap
💉 şırınga aşı
🛒 alışveriş arabası
🎓 mezuniyet kep
👑 taç kral
💍 yüzük nişan
👓 gözlük
👕 tişört
👗 elbise
👟 spor ayakkabı
✅ tamam onay tik
☑️ işaretli kutu
✔️ onay tik
❌ çarpı hayır yanlış
❎ çarpı
❓ soru işareti
❗ ünlem önemli
‼️ çift ünlem
⚠️ uyarı dikkat
🚫 yasak
⛔ giriş yok
🔞 on sekiz yaş
♻️ geri dönüşüm
🆗 tamam ok
🆕 yeni
🆒 havalı
🔝 en iyi
🔴 kırmızı daire
🟢 yeşil daire
🔵 mavi daire
⬆️ yukarı ok
⬇️ aşağı ok
➡️ sağ ok
⬅️ sol ok
🔁 tekrar
▶️ oynat
⏸️ duraklat
🔔 zil bildirim
🔕 sessiz zil
🎵 nota müzik
➕ artı
➖ eksi
✖️ çarpı
➗ bölü
💲 dolar işareti
™️ ticari marka
©️ telif
🇹🇷 türkiye bayrak türk
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_search_finds_without_marks() {
        let r = search("gul");
        assert!(r.contains(&"🌹".to_string()), "{r:?}");
        assert!(r.contains(&"😂".to_string()), "{r:?}");
        assert!(search("kalp").contains(&"❤️".to_string()));
        assert!(search("KIRMIZI KALP").contains(&"❤️".to_string()));
        assert!(search(":thumbsup").contains(&"👍".to_string()));
        assert!(search("teşekkür").contains(&"🙏".to_string()));
        assert!(search("   ").is_empty());
    }

    #[test]
    fn words_are_known_emoji() {
        for line in TURKISH.lines().filter(|l| !l.trim().is_empty()) {
            let e = line.split(' ').next().unwrap();
            assert!(emojis::get(e).is_some(), "unknown emoji in table: {line}");
        }
    }

    #[test]
    fn recent_moves_to_front_and_is_capped() {
        let mut r = Vec::new();
        for i in 0..40 {
            remember(&mut r, &i.to_string());
        }
        remember(&mut r, "35");
        assert_eq!(r.len(), RECENT);
        assert_eq!(r[0], "35");
        assert_eq!(r.iter().filter(|x| *x == "35").count(), 1);
    }

    #[test]
    fn categories_are_full_and_drawable() {
        let smileys = category(1, &[]);
        assert!(smileys.len() > 100);
        assert_eq!(smileys[0], "😀");
        // Emoji 15.1+ (e.g. 🙂‍↔️ head shaking) is beyond what fonts draw.
        assert!(!smileys.iter().any(|e| e == "🙂‍↔️"));
        assert_eq!(category(0, &["😀".into()]), ["😀"]);
        assert_eq!(tabs().len(), if cfg!(windows) { 9 } else { 10 });
    }
}
