# Hafif

Rust ile yazılmış, hafif bir WhatsApp masaüstü istemcisi. Arayüz [Slint](https://slint.dev),
WhatsApp bağlantısı [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust) kütüphanesiyle.

> **Uyarı:** Bu resmi olmayan bir istemcidir, WhatsApp veya Meta ile ilgisi yoktur. Kullanmak
> WhatsApp kullanım şartlarına aykırıdır ve hesabın kısıtlanmasına ya da banlanmasına yol açabilir.

## Şu an neler var

- "Liquid glass" arayüz: yıldızlı arka plan üzerinde yüzen cam paneller, kendi başlık çubuğu
- Görünüm ayarları (sol menüde çark): bulanıklık, cam yoğunluğu, arka plan karartma, vurgu rengi,
  arka plan resmini aç/kapa; `settings.json` içinde saklanır
- Sol menüden filtre: tüm sohbetler, okunmamış, gruplar, arşiv
- Sohbet başlığındaki "···" menüsünden arşivle, sabitle, sessize al (telefona da işlenir)
- WhatsApp'ta sabitlenmiş sohbetler listenin üstünde kutucuk olarak görünür

- QR kodla ya da telefon numarasıyla (8 haneli kod) bağlanma, oturum kaydı
- Sohbet listesi, okunmamış sayısı, profil fotoğrafları
- Topluluklar (community) tek satır olarak listelenir, tıklayınca grupları altında açılır; duyuru grubunda
  yönetici değilsen yazma kutusu yerine bilgi çıkar
- Sessize alınmış sohbetler: zil ikonu, gri rozet, bildirim yok, pencere başlığındaki sayıya katılmaz
- Gruplarda numarası gizli (LID) üyelerin adı, telefon numarası eşlemesinden bulunur
- Arama: isimde Türkçe harflerden bağımsız ("ayse" → "Ayşe", "istanbul" → "İSTANBUL"), numarayla da bulur
- Yazılı mesaj gönderme ve alma (gruplar dahil)
- Fotoğraf, video, GIF, belge, ses ve sticker alma: fotoğraf ve stickerlar kendiliğinden iner, diğerleri
  tıklayınca iner ve sistemdeki uygulamayla açılır; inene kadar mesajla gelen bulanık önizleme görünür
- Dosya gönderme: ataç butonu ya da dosyayı pencereye sürükleyip bırakma (tek dosyada yazılan metin açıklama olur)
- Rehberdeki kayıtlı isimler (telefondaki adres defteri), WhatsApp'taki adın önüne geçer
- Sağ tık menüleri: sohbetlerde sabitle, okundu/okunmadı, süreli sessize al, arşivle, ad/numara kopyala;
  mesajlarda kopyala, tekrar gönder, tam tarih
- İlk bağlanmada geçmiş sohbetlerin yüklenmesi
- Masaüstü bildirimleri (ayarlardan kapatılabilir, içerik gizlenebilir, deneme bildirimi), pencere başlığında okunmamış sayısı
- Mesaj durumu: gönderiliyor, gönderildi, gönderilemedi; gönderilemeyen mesaja tıklayınca tekrar denenir
- Mesaja çift tıklayınca kopyalama
- Sohbetler arasında geçerken yarım kalan mesaj (taslak) korunur
- Yukarıdaki eski mesajları okurken yeni mesaj gelirse sayfa kaymaz, "en alta in" butonu çıkar
- Her mesaj diskte saklanır (SQLite, `hafif.db`); en üste kaydırınca eski mesajlar diskten yüklenir.
  Eski sürümün `chats.json` dosyası ilk açılışta kendiliğinden taşınır

Henüz yok: medya gösterme/gönderme, okundu bilgisi gönderme, yanıtlama, tepkiler, aramalar.

## Çalıştırma (Windows)

En kolayı: GitHub'da **Actions > Windows build** altındaki son çalışmadan `hafif-windows`
dosyasını indirip `hafif.exe`'yi aç.

Kendin derlemek istersen [Rust](https://rustup.rs) kur, sonra:

```
cargo run --release
```

Oturum ve sohbet önbelleği `%LOCALAPPDATA%\Hafif` klasöründe durur. Çıkış yapmak için bu klasörü silip
telefondan bağlı cihazı kaldırman yeterli.

## Geliştirme

`HAFIF_DEMO` değişkenine `main`, `group`, `community`, `media`, `settings`, `extras`, `empty` ya da `login` vererek uygulama örnek verilerle, internete bağlanmadan açılır.
Tasarım üzerinde çalışırken işe yarar. Demo gerçek önbelleğe dokunmaz. Sistemin geçici klasöründeki `hafif-demo/pics` içine
`<jid>.jpg` adıyla (`@` ve `.` yerine `_`) resim koyarsan avatar olarak görünür. Demoda içinde "hata" geçen mesaj gönderilemez, böylece
tekrar deneme de denenebilir.

```
cargo test                               # birim testleri
cargo clippy --all-targets -- -D warnings
cargo fmt
```

GitHub Actions her push'ta format, clippy ve testleri çalıştırır, sonra Windows sürümünü derler.

### Dosyalar

Arayüz (`ui/`):

- `app.slint`: ana pencere, görünümleri birleştirir
- `theme.slint`: renkler, ölçüler ve kullanıcının değiştirebildiği görünüm ayarları
- `titlebar.slint`: kendi başlık çubuğumuz ve kenardan boyutlandırma
- `nav.slint`: sol menü (filtreler, ayarlar)
- `settings.slint`: görünüm ayarları paneli
- `assets/`: arka plan resmi ve cam paneller için bulanık kopyası
- `types.slint`: Rust'tan gelen veri tipleri (`ChatItem`, `MsgItem`, `View`, `MsgStatus`)
- `widgets.slint`: ortak küçük parçalar (avatar, butonlar, toast)
- `login.slint`, `chat-list.slint`, `chat-view.slint`: ekranlar

Kod (`src/`):

- `main.rs`: başlatma, arayüz olaylarını arka plana bağlama
- `backend/mod.rs`: WhatsApp bağlantısı, komutlar (gönder, tekrar dene, eşleştir)
- `backend/events.rs`: WhatsApp olaylarını önbelleğe işleme
- `backend/groups.rs`: topluluk yapısı, yazma izni, profil fotoğrafları, rehber
- `backend/media.rs`: medyayı mesajdan okuma, indirme, önizleme, dosya gönderme
- `chatlist.rs`: sohbet listesinin satırları (açılır kapanır topluluklar, filtreler, sabitlenenler)
- `settings.rs`: görünüm ayarlarını yükleme ve kaydetme
- `window.rs`: başlık çubuğu düğmeleri, pencereyi taşıma ve boyutlandırma
- `state.rs`: iki iş parçacığının paylaştığı durum, kaydetme
- `store.rs`: bellekteki sohbetler ve mesajlar
- `db.rs`: diskteki önbellek (SQLite): her mesaj, sohbetler, isimler; eski JSON'dan taşıma
- `format.rs`: tarih, önizleme, arama gibi saf metin işleri
- `ui.rs`: veriyi Slint modellerine aktaran kısım
- `demo.rs`: örnek veriler
