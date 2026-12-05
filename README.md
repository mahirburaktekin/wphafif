# Hafif

Rust ile yazılmış, hafif bir WhatsApp masaüstü istemcisi. Arayüz [Slint](https://slint.dev),
WhatsApp bağlantısı [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust) kütüphanesiyle.

> **Uyarı:** Bu resmi olmayan bir istemcidir, WhatsApp veya Meta ile ilgisi yoktur. Kullanmak
> WhatsApp kullanım şartlarına aykırıdır ve hesabın kısıtlanmasına ya da banlanmasına yol açabilir.

## Şu an neler var

- QR kodla ya da telefon numarasıyla (8 haneli kod) bağlanma, oturum kaydı
- Sohbet listesi, arama, okunmamış sayısı
- Yazılı mesaj gönderme ve alma (gruplar dahil), medya mesajları yazı olarak görünür (`[Fotoğraf]` gibi)
- İlk bağlanmada geçmiş sohbetlerin yüklenmesi
- Masaüstü bildirimleri, pencere başlığında okunmamış sayısı
- Mesaj durumu: gönderiliyor, gönderildi, gönderilemedi
- Mesaja çift tıklayınca kopyalama
- Sohbetler arasında geçerken yarım kalan mesaj (taslak) korunur
- Yukarıdaki eski mesajları okurken yeni mesaj gelirse sayfa kaymaz, "en alta in" butonu çıkar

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

`HAFIF_DEMO` değişkenine `main`, `group`, `long`, `extras`, `empty` ya da `login` vererek uygulama örnek verilerle, internete bağlanmadan açılır.
Tasarım üzerinde çalışırken işe yarar.

- `ui/app.slint`: bütün arayüz
- `src/backend.rs`: WhatsApp bağlantısı ve olaylar
- `src/store.rs`: yerel sohbet önbelleği
- `src/ui.rs`: veriyi arayüze aktaran kısım
