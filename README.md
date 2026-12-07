# Hafif

Rust ile yazılmış, hafif bir WhatsApp masaüstü istemcisi. Arayüz [Slint](https://slint.dev),
WhatsApp bağlantısı [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust) kütüphanesiyle.

> **Uyarı:** Bu resmi olmayan bir istemcidir, WhatsApp veya Meta ile ilgisi yoktur. Kullanmak
> WhatsApp kullanım şartlarına aykırıdır ve hesabın kısıtlanmasına ya da banlanmasına yol açabilir.

## Şu an neler var

- QR kodla ya da telefon numarasıyla (8 haneli kod) bağlanma, oturum kaydı
- Profil ve grup fotoğrafları
- Sohbet listesi, arama, filtreler: Tümü, Okunmamış, Gruplar, Topluluklar, Arşiv
- Topluluklar: topluluğa bağlı gruplar ve duyuru kanalı etiketli görünür
- Okundu bilgisi: tek tik, çift tik, mavi tik; açtığın sohbetteki mesajlar karşıya okundu gider
- Yanıtlama (alıntılı), tepki verme, mesaj düzenleme (15 dk), kopyalama
- Mesaj silme: benden sil ve herkesten sil
- Mesaj sabitleme (üstte sabitli mesaj şeridi) ve sohbet sabitleme
- Sohbeti sessize alma, arşivleme, okunmadı işaretleme, silme
- "yazıyor…", çevrimiçi ve son görülme
- Fotoğraf/video önizlemesi, tıklayınca indirip açma
- 📎 menüsü: belge, fotoğraf/video, ses dosyası, anket ve resimden yeni çıkartma gönderme
- Çıkartmalar: gelen çıkartmalar resim olarak görünür, çıkartma seçiciden tekrar gönderilir
- Kendi cam başlık çubuğu (sürükleyip taşı, çift tıkla büyüt, kenarlardan boyutlandır)
- Masaüstü bildirimleri (sessize alınanlar hariç), başlıkta okunmamış sohbet sayısı
- Sohbetler arasında geçerken taslak korunur, yukarıyı okurken sayfa kaymaz
- Sohbeti dışa aktarma (sohbet menüsü): WhatsApp biçiminde TXT, HTML ya da JSON; tüm geçmiş, istenirse medyayla birlikte .zip
- Birden fazla mesaj seçme (menüde "Seç"): toplu kopyala, ilet, benden sil, herkesten sil; Esc çıkar

Mesajlarda ve sohbetlerde sağ tık ya da üzerine gelince çıkan **⌄** butonu bütün işlemleri açar.
Mesaja çift tıklamak yanıtlar.

Henüz yok: kamera, kişi kartı, etkinlik, aramalar.

## Çalıştırma (Windows)

En kolayı: GitHub'da **Actions > Windows build** altındaki son çalışmadan `hafif-windows`
dosyasını indirip `hafif.exe`'yi aç.

Kendin derlemek istersen [Rust](https://rustup.rs) ve [Strawberry Perl](https://strawberryperl.com) kur
(veritabanı şifrelemesi için OpenSSL kaynaktan derleniyor; Perl bunun için gerekli, ilk derleme birkaç dakika uzun sürer), sonra:

```
cargo run --release
```

Oturum ve sohbet önbelleği `%LOCALAPPDATA%\Hafif` klasöründe durur. Çıkış yapmak için bu klasörü silip
telefondan bağlı cihazı kaldırman yeterli.

**Şifreleme:** Ayarlar > Şifreleme'den bir parola belirlersen mesaj veritabanı (`hafif.db`) ve WhatsApp
oturumu (`session.db`) SQLCipher ile şifrelenir ve Hafif her açılışta parolayı sorar. Parolayı unutursan
veriler kurtarılamaz; o durumda klasörü silip telefonu yeniden bağlaman gerekir. Medya dosyaları henüz şifrelenmiyor.

## Geliştirme

`HAFIF_DEMO` değişkenine `main`, `group`, `community`, `long`, `extras`, `select`, `export`, `empty` ya da `login` vererek uygulama örnek verilerle, internete bağlanmadan açılır.
Tasarım üzerinde çalışırken işe yarar.

Arayüzü canlı önizlemek için VS Code'a **Slint** eklentisini kur ve `ui/app.slint` dosyasında
"Show Preview"a bas; kaydettikçe önizleme anında güncellenir.

Testler: `cargo test` (veri katmanı, WhatsApp mesaj çözümleme ve gerçek pencere üzerinde arayüz testleri).

- `ui/app.slint`: bütün arayüz
- `src/backend.rs`: WhatsApp bağlantısı ve olaylar
- `src/store.rs`: yerel sohbet önbelleği
- `src/ui.rs`: veriyi arayüze aktaran kısım

## Sürüm yayınlama (otomatik güncelleme için)

Uygulama, Ayarlar > "Güncellemeleri denetle" ile ve günde bir kez kendiliğinden GitHub'daki son sürümü (Releases) denetler. Bir sürümün kurulabilmesi için:

- Etiket `vX.Y.Z` biçiminde ve `Cargo.toml`'daki sürümden büyük olmalı.
- Sürüme şu dosyalar eklenmeli: `hafif-windows-x64.exe` (macOS: `hafif-macos-aarch64` / `hafif-macos-x86_64`, Linux: `hafif-linux-x86_64`) ve `SHA256SUMS` (`sha256sum hafif-* > SHA256SUMS`).

İndirilen dosya `SHA256SUMS` ile doğrulanmadan kurulmaz. Günlük `%LOCALAPPDATA%\Hafif\hafif.log`, çökme raporları `%LOCALAPPDATA%\Hafif\crashes\` içinde.
