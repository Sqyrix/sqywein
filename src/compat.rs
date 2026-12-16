//! Narrow compatibility rules; browser identity and certificate checks stay native.
fn parts(url:&str)->Option<(&str,&str)>{
    let (scheme,rest)=url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https"){return None;}
    let end=rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority=&rest[..end];
    if authority.is_empty()||authority.contains(['@','\\']){return None;}
    let path=rest[end..].split(['?','#']).next().unwrap_or("");
    Some((authority,path))
}
fn challenge_path(path:&str)->bool{path.starts_with("/cdn-cgi/challenge-platform/")}
/// Only actual verification endpoints, never the entire CDN or /cdn-cgi/ tree.
pub fn verification_resource(url:&str,page:&str)->bool{
    let Some((host,path))=parts(url)else{return false;};
    let provider=host.eq_ignore_ascii_case("challenges.cloudflare.com")||host.eq_ignore_ascii_case("challenges.cloudflare.com:443");
    if provider&&(challenge_path(path)||path.starts_with("/turnstile/v0/")){return true;}
    challenge_path(path)&&parts(page).is_some_and(|(origin,_)|origin.eq_ignore_ascii_case(host))
}
pub const VERIFICATION_URL: &str = r#"(value)=>{try{const u=new URL(value,location.href);return u.protocol==='https:'&&(u.pathname.startsWith('/cdn-cgi/challenge-platform/')||(u.hostname==='challenges.cloudflare.com'&&u.pathname.startsWith('/turnstile/v0/')));}catch{return false;}}"#;
/// Verification frames receive no autofill, cosmetic scanning or API instrumentation.
pub fn guard_script(script:&str)->String{
    format!("(()=>{{const __sqVerificationURL={VERIFICATION_URL};if(__sqVerificationURL(location.href))return;{script}\n}})();")
}
#[cfg(test)]mod tests{
 use super::*;
 #[test]fn verification_exceptions_are_scoped(){
  let page="https://example.test/";
  for url in ["https://example.test/cdn-cgi/challenge-platform/h/b/flow/1","https://challenges.cloudflare.com/turnstile/v0/api.js","https://challenges.cloudflare.com:443/cdn-cgi/challenge-platform/h/b/turnstile"]{assert!(verification_resource(url,page),"{url}");}
  for url in ["http://challenges.cloudflare.com/turnstile/v0/api.js","https://challenges.cloudflare.com.evil.test/turnstile/v0/api.js","https://challenges.cloudflare.com@evil.test/turnstile/v0/api.js","https://evil.test/cdn-cgi/challenge-platform/h/b/flow/1","https://example.test/cdn-cgi/rum","https://example.test/?next=/cdn-cgi/challenge-platform/","https://challenges.cloudflare.com/ads.js"]{assert!(!verification_resource(url,page),"{url}");}
 }
}
