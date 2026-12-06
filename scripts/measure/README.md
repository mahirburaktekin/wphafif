# Kaynak ölçümü

Hafif'in gerçek RAM, CPU ve GPU kullanımını ölçen betikler. Tahmin değil,
çalışan sürecin kendi sayaçları okunur. Önce release derlemesi:

```bash
cargo build --release
```

## macOS

```bash
scripts/measure/measure.sh                     # main group settings voice-live
WINDOW=60 WARMUP=40 scripts/measure/measure.sh real   # kendi hesabınla
GPU=1 scripts/measure/measure.sh main          # GPU da (şifre ister)
```

- **RAM**: `phys_footprint`, Activity Monitor'deki "Bellek" sütunu. Şu anki,
  pencere ortalaması, pencere tepesi ve açılıştan beri tepe.
- **CPU**: pencere içinde harcanan işlemci süresi / geçen süre. Tek çekirdek
  = %100.
- **GPU**: macOS süreç başına GPU süresini yalnızca root'a veriyor; `GPU=1`
  ile `powermetrics --show-process-gpu` kullanılır ("GPU ms/s" / 10 = %).
  Sistem geneli GPU kullanımı (ioreg) pencere birleştirme yüzünden çok
  gürültülü, kullanılmıyor.
- Ölçerken ekran açık olmalı (kilitliyken pencere çizilmez, betik durur)
  ve fare imleci Hafif penceresinin dışında durmalı: üzerine gelince
  hareketli çıkartmalar oynar, hover efektleri yeniden çizer.
- `procstat.c` ilk çalıştırmada `clang` ile derlenir (Xcode komut satırı
  araçları).

## Windows

```powershell
powershell -ExecutionPolicy Bypass -File scripts\measure\measure.ps1
powershell -ExecutionPolicy Bypass -File scripts\measure\measure.ps1 -Modes real -Window 60 -Warmup 40
```

- **RAM**: özel çalışma kümesi (Görev Yöneticisi'ndeki "Bellek") ve private bytes.
- **CPU**: tek çekirdek = %100; "CPU (TM)" Görev Yöneticisi gibi çekirdek
  sayısına bölünmüş hali.
- **GPU**: süreç GPU motorlarının kullanımı, en yoğun motor türü (Görev
  Yöneticisi'nin GPU sütunu). Yönetici gerekmez.

## Senaryolar

| Mod | Ne |
|---|---|
| `main` | Ana ekran, birebir sohbet açık, boşta |
| `group` | Grup sohbeti açık (anket, hareketli çıkartma, yazıyor…) |
| `settings` | Ayarlar sayfası |
| `voice-live` | Ses kaydı aurorası (sürekli animasyon) |
| `real` | Kendi hesabın: bağlanma ve senkrondan sonra boşta |

PR'lara ölçüm eklerken: hangi commit, hangi makine, hangi senaryo; değişiklik
kaynak kullanımını etkileyebiliyorsa önce/sonra.

## Sonuçlar

### macOS — Apple M2, 8 çekirdek, release, `6158425` (2026-12-06)

| Senaryo | CPU | RAM | Açılıştan beri tepe |
|---|---|---|---|
| `main` | %0–0.9 | 194–204 MB | 211–220 MB |
| `group` | **%9–11** | 194–217 MB | 207–230 MB |
| `settings` | %0–0.4 | 145 MB | 157–161 MB |
| `voice-live` | %9–35 | 183–210 MB | 208–217 MB |
| `real` (boşta, 60 sn) | %3.7 | 130 MB | 160 MB |

- `group` ~%10 CPU: ölçümde imleç pencerenin üstündeydi, hareketli çıkartma
  üzerine gelince oynuyordu. İmleç dışarıdayken tekrar ölçülecek.
- Çizim GPU'da (Skia/Metal): aynı aurora `SLINT_BACKEND=winit-skia-software`
  ile %100 CPU, `winit-femtovg` ile 400 MB RAM.
- GPU yüzdesi henüz `GPU=1` ile ölçülmedi.

### Windows

Henüz ölçülmedi.
