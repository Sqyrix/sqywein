# 0.5.5 site uyumluluğu

## İncelemede bulunanlar ve değişiklikler

- Sekme uyutma betiği `fetch` çağrısında RequestInit.method özelliğini motorla birlikte tekrar okuyordu. Yan etkili getter’lar ve argümansız çağrılar native davranıştan ayrılabiliyordu. Artık argümanlar doğrudan aktarılır; bekleyen GET istekleri dahil ağ etkinliği korunur ve hata/iptal sayacı dengelenir.
- XHR nesnesinin POST sonrasında GET için yeniden açılması, geçersiz/tekrarlanan send ve open içinden olayla başlatılan yeni istekler için izleme düzeltildi. open argümanlarının içeriğine bakılmaz, native dönüş ve istisnalar korunur.
- WebSocket, EventSource ve RTCPeerConnection alt sınıflarında newTarget korunur.
- İçerik filtresi yalnızca HTTPS doğrulama uç noktalarına istisna uygular: challenges.cloudflare.com üzerindeki turnstile/v0 ve challenge-platform yolları ile ana sayfanın kendi origin’indeki challenge-platform yolları. Alan adı benzerlikleri, HTTP, diğer üçüncü taraflar ve /cdn-cgi/rum gibi analiz uç noktaları bu istisnaya girmez.
- Bilinen doğrulama çerçevelerinde uygulamanın form, kozmetik tarama ve ağ API betikleri çalışmaz. Doğrulama çerçevesi belge içinde bulunduğu sürece sekme uyutması konservatif kalır; mesaj yanıtı için 1,2 saniye beklemek yerine doğrudan ertelenir.
- Doğrulama işaretleri bulunan üst belgede çeviri ve kozmetik müdahale engellenir; mevcut kendi gizleme stillerimiz kaldırılır. Tarayıcı kimliği, TLS doğrulaması ve çerez güvenliği değiştirilmez.
- XHR ve Fetch aynı canonical xmlhttprequest filtre türüne eşlenir.

## Doğrulama ve sınırlar

Rust testleri, aynı alandaki analiz isteği engellenmeye devam ederken doğrulama betiğinin yüklenmesini denetler. Yerel tarayıcı paketi gerçek gömülü betikleri çalıştırır; 16 API/iptal/alt sınıf/doğrulama bağlamı regresyonu içerir. Üretim doğrulamaları otomatik çözülmez.

Kullanıcının bildirdiği memedublaj.com, düz HTTP tanı isteğinde Cloudflare tarafından 403, cf-mitigated: challenge ve Just a moment başlığıyla yanıtlandı. Bu tanı, etkileşimli tarayıcıda doğrulamanın geçtiğini veya başarısız olduğunu tek başına kanıtlamaz. Canlı oturum sonucunun kullanıcıyla kontrolü gerekir.

Cloudflare gömülü ve değiştirilmiş tarayıcılar için sınırlı destek bildiriyor; IP itibarı, site kuralları, uzantılar ve motor sürümü de sonucu etkileyebilir. Değişiklikler bütün Cloudflare sitelerinin açılacağı garantisi değildir.

## Birincil kaynaklar

- [Cloudflare: desteklenen tarayıcılar ve gömülü bağlamlar](https://developers.cloudflare.com/cloudflare-challenges/reference/supported-browsers/)
- [Cloudflare: sorun giderme](https://developers.cloudflare.com/cloudflare-challenges/troubleshooting/)
- [Microsoft: WebView2 performans önerileri](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance)

Yeni sürüm için karşılaştırmalı RAM/CPU tasarrufu rakamı üretilmedi. İstek/çerçeve korumaları veri kaybını önlemek için uyutmayı bazı sayfalarda bilerek erteler.
