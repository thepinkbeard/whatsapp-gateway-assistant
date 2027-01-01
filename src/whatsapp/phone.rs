//! Brazilian mobile JID resolution for outbound WhatsApp sends.
//!
//! Storage keys (`normalize_phone`) still drop the ninth digit so history,
//! whitelist, check-in and assistant matches stay stable. Delivery uses the
//! form WhatsApp actually registered, which for DDDs 11–28 is usually WITH
//! that digit.

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::RwLock;
use tracing::warn;

use crate::{
    error::AppError,
    whatsapp::client::{Client, Jid},
};

/// How long a successful JID resolution stays in memory.
///
/// WhatsApp registration of a phone number (and whether that account lives
/// with or without the Brazilian ninth digit) almost never changes within a
/// day. Twenty-four hours matches the tracked-message TTL, so a retry or a
/// follow-up send in the same conversation does not pay for another usync IQ.
/// After a day the next send asks WhatsApp again, in case the number was
/// ported or the registered form changed. The history window is independent
/// (`HISTORY_RETENTION_HOURS`).
pub const RESOLUTION_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const NOT_REGISTERED: &str = "Phone number is not registered on WhatsApp";

/// DDDs whose mobiles keep the ninth digit when the WhatsApp lookup cannot run.
///
/// Default: 11–28 keep the 9, every other DDD drops it. Override with
/// `BR_NINTH_DIGIT_KEEP_DDDS` (`11-28` or `11,12,21-28`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeepNinthDigitDdds {
    ddds: BTreeSet<u8>,
}

impl Default for KeepNinthDigitDdds {
    fn default() -> Self {
        Self {
            ddds: (11..=28).collect(),
        }
    }
}

impl KeepNinthDigitDdds {
    pub fn keeps(&self, ddd: u8) -> bool {
        self.ddds.contains(&ddd)
    }
}

/// Parse `BR_NINTH_DIGIT_KEEP_DDDS`. `None` or blank uses the default 11–28.
pub fn parse_keep_ninth_digit_ddds(
    value: Option<&str>,
) -> Result<KeepNinthDigitDdds, &'static str> {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(KeepNinthDigitDdds::default());
    };
    let mut ddds = BTreeSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("BR_NINTH_DIGIT_KEEP_DDDS has an empty entry");
        }
        if let Some((start, end)) = part.split_once('-') {
            let start = parse_ddd(start.trim())?;
            let end = parse_ddd(end.trim())?;
            if start > end {
                return Err("BR_NINTH_DIGIT_KEEP_DDDS range start must be <= end");
            }
            ddds.extend(start..=end);
        } else {
            ddds.insert(parse_ddd(part)?);
        }
    }
    if ddds.is_empty() {
        return Err("BR_NINTH_DIGIT_KEEP_DDDS must list at least one DDD");
    }
    Ok(KeepNinthDigitDdds { ddds })
}

fn parse_ddd(value: &str) -> Result<u8, &'static str> {
    let ddd: u8 = value
        .parse()
        .map_err(|_| "BR_NINTH_DIGIT_KEEP_DDDS entries must be DDDs 11-99")?;
    if (11..=99).contains(&ddd) {
        Ok(ddd)
    } else {
        Err("BR_NINTH_DIGIT_KEEP_DDDS entries must be DDDs 11-99")
    }
}

/// Drop the extra 9 after the DDD on a 13-digit Brazilian mobile.
pub fn without_brazil_ninth_digit(digits: String) -> String {
    if is_brazil_mobile_with_ninth(&digits) {
        let mut key = String::with_capacity(12);
        key.push_str(&digits[..4]);
        key.push_str(&digits[5..]);
        return key;
    }
    digits
}

/// Insert the extra 9 after the DDD on a 12-digit Brazilian mobile.
pub fn with_brazil_ninth_digit(digits: &str) -> Option<String> {
    if !is_brazil_mobile_without_ninth(digits) {
        return None;
    }
    let mut with_nine = String::with_capacity(13);
    with_nine.push_str(&digits[..4]);
    with_nine.push('9');
    with_nine.push_str(&digits[4..]);
    Some(with_nine)
}

fn is_brazil_mobile_with_ninth(digits: &str) -> bool {
    let bytes = digits.as_bytes();
    bytes.len() == 13
        && digits.starts_with("55")
        && brazil_ddd(digits).is_some()
        && bytes[4] == b'9'
}

fn is_brazil_mobile_without_ninth(digits: &str) -> bool {
    // After `normalize_phone` drops the extra 9, the remaining 8 digits can
    // start with 2–9 (`5511933001448` → `551133001448`). A 12-digit `55`
    // number is therefore always a candidate for the dual lookup.
    digits.len() == 12 && digits.starts_with("55") && brazil_ddd(digits).is_some()
}

fn brazil_ddd(digits: &str) -> Option<u8> {
    digits
        .get(2..4)?
        .parse()
        .ok()
        .filter(|ddd| (11..=99).contains(ddd))
}

/// Both WhatsApp forms of a Brazilian mobile, plus the DDD used by the fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrazilMobileVariants {
    pub with_ninth: String,
    pub without_ninth: String,
    pub ddd: u8,
}

impl BrazilMobileVariants {
    pub fn from_digits(digits: &str) -> Option<Self> {
        if is_brazil_mobile_with_ninth(digits) {
            let without_ninth = without_brazil_ninth_digit(digits.to_owned());
            let ddd = brazil_ddd(digits)?;
            return Some(Self {
                with_ninth: digits.to_owned(),
                without_ninth,
                ddd,
            });
        }
        if is_brazil_mobile_without_ninth(digits) {
            let with_ninth = with_brazil_ninth_digit(digits)?;
            let ddd = brazil_ddd(digits)?;
            return Some(Self {
                with_ninth,
                without_ninth: digits.to_owned(),
                ddd,
            });
        }
        None
    }

    fn cache_key(&self) -> &str {
        &self.without_ninth
    }

    fn fallback(&self, keep: &KeepNinthDigitDdds) -> String {
        if keep.keeps(self.ddd) {
            self.with_ninth.clone()
        } else {
            self.without_ninth.clone()
        }
    }
}

/// One usync hit, reduced to what the resolver needs.
///
/// Registration is taken from `is_registered` of the lookup that queried this
/// phone. The returned JID is ignored: it may be a LID, and the send path
/// always uses the queried phone digits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupHit {
    pub queried: String,
    pub is_registered: bool,
}

pub trait PhoneLookup: Send + Sync {
    fn is_connected(&self) -> bool;
    fn lookup(&self, phones: &[String]) -> impl Future<Output = Result<Vec<LookupHit>, ()>> + Send;
}

pub struct ClientLookup<'a> {
    client: &'a Client,
}

impl<'a> ClientLookup<'a> {
    pub fn new(client: &'a Client) -> Self {
        Self { client }
    }
}

impl PhoneLookup for ClientLookup<'_> {
    fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    fn lookup(&self, phones: &[String]) -> impl Future<Output = Result<Vec<LookupHit>, ()>> + Send {
        let jids: Vec<Jid> = phones.iter().cloned().map(Jid::pn).collect();
        let queried = phones.to_vec();
        async move {
            let results = self
                .client
                .contacts()
                .is_on_whatsapp(&jids)
                .await
                .map_err(|_| ())?;
            Ok(hits_from_results(&queried, &results))
        }
    }
}

/// Map a lookup response onto the phones that were queried.
///
/// Each Brazilian variant is queried alone, so any `is_registered` result in
/// that response belongs to the queried phone. Matching the returned JID is
/// unsafe: `IsOnWhatsAppResult.jid` may be a LID, `pn_jid` may be absent, and
/// the library does not document that order or identity follow the request.
fn hits_from_results(
    queried: &[String],
    results: &[whatsapp_rust::IsOnWhatsAppResult],
) -> Vec<LookupHit> {
    let is_registered = results.iter().any(|result| result.is_registered);
    queried
        .iter()
        .map(|phone| LookupHit {
            queried: phone.clone(),
            is_registered,
        })
        .collect()
}

fn lookup_registered(hits: &[LookupHit]) -> bool {
    hits.iter().any(|hit| hit.is_registered)
}

fn brazil_lookup_fallback(variants: &BrazilMobileVariants, keep: &KeepNinthDigitDdds) -> String {
    warn!(
        ddd = variants.ddd,
        "WhatsApp phone lookup failed; using the DDD ninth-digit fallback"
    );
    variants.fallback(keep)
}

/// Pick the registered variant. If both are registered, keep the ninth digit
/// only when the fallback rule would keep it for that DDD.
fn choose_registered_variant(
    variants: &BrazilMobileVariants,
    with_ninth_registered: bool,
    without_ninth_registered: bool,
    keep: &KeepNinthDigitDdds,
) -> Option<String> {
    match (with_ninth_registered, without_ninth_registered) {
        (true, false) => Some(variants.with_ninth.clone()),
        (false, true) => Some(variants.without_ninth.clone()),
        (true, true) => Some(variants.fallback(keep)),
        (false, false) => None,
    }
}

#[derive(Clone)]
struct CacheEntry {
    phone: String,
    expires_at: Instant,
}

/// Shared in-memory resolver used by the primary and personal sessions.
pub struct PhoneResolver {
    cache: RwLock<HashMap<String, CacheEntry>>,
    keep_ninth: KeepNinthDigitDdds,
    ttl: Duration,
}

impl PhoneResolver {
    pub fn new(keep_ninth: KeepNinthDigitDdds) -> Self {
        Self::with_ttl(keep_ninth, RESOLUTION_CACHE_TTL)
    }

    pub fn with_ttl(keep_ninth: KeepNinthDigitDdds, ttl: Duration) -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
            keep_ninth,
            ttl,
        }
    }

    /// Resolve the phone WhatsApp should receive. `phone` is already normalized.
    pub async fn resolve<L: PhoneLookup>(
        &self,
        lookup: &L,
        phone: &str,
    ) -> Result<String, AppError> {
        if let Some(variants) = BrazilMobileVariants::from_digits(phone) {
            return self.resolve_brazil_mobile(lookup, &variants).await;
        }
        self.resolve_single(lookup, phone).await
    }

    /// Same as [`Self::resolve`], but a lookup failure falls back instead of
    /// erroring. Used by the contact-card `waid`, which still has to render.
    pub async fn resolve_or_fallback<L: PhoneLookup>(&self, lookup: &L, phone: &str) -> String {
        match self.resolve(lookup, phone).await {
            Ok(resolved) => resolved,
            Err(_) => self.fallback_phone(phone),
        }
    }

    pub fn fallback_phone(&self, phone: &str) -> String {
        BrazilMobileVariants::from_digits(phone)
            .map(|variants| variants.fallback(&self.keep_ninth))
            .unwrap_or_else(|| phone.to_owned())
    }

    async fn resolve_brazil_mobile<L: PhoneLookup>(
        &self,
        lookup: &L,
        variants: &BrazilMobileVariants,
    ) -> Result<String, AppError> {
        if let Some(cached) = self.cached(variants.cache_key()).await {
            return Ok(cached);
        }
        if !lookup.is_connected() {
            return Ok(variants.fallback(&self.keep_ninth));
        }
        // One variant per usync call: registration is `is_registered` of that
        // call, independent of the returned JID and of response order.
        let with_ninth = match lookup
            .lookup(std::slice::from_ref(&variants.with_ninth))
            .await
        {
            Ok(hits) => lookup_registered(&hits),
            Err(()) => return Ok(brazil_lookup_fallback(variants, &self.keep_ninth)),
        };
        let without_ninth = match lookup
            .lookup(std::slice::from_ref(&variants.without_ninth))
            .await
        {
            Ok(hits) => lookup_registered(&hits),
            Err(()) => return Ok(brazil_lookup_fallback(variants, &self.keep_ninth)),
        };
        match choose_registered_variant(variants, with_ninth, without_ninth, &self.keep_ninth) {
            Some(resolved) => {
                self.store(variants.cache_key(), &resolved).await;
                Ok(resolved)
            }
            None => Err(AppError::InvalidRequest(NOT_REGISTERED)),
        }
    }

    async fn resolve_single<L: PhoneLookup>(
        &self,
        lookup: &L,
        phone: &str,
    ) -> Result<String, AppError> {
        if let Some(cached) = self.cached(phone).await {
            return Ok(cached);
        }
        if !lookup.is_connected() {
            return Ok(phone.to_owned());
        }
        match lookup.lookup(&[phone.to_owned()]).await {
            Ok(hits) => {
                if lookup_registered(&hits) {
                    self.store(phone, phone).await;
                    Ok(phone.to_owned())
                } else {
                    Err(AppError::InvalidRequest(NOT_REGISTERED))
                }
            }
            Err(()) => Err(AppError::WhatsAppSendFailed),
        }
    }

    async fn cached(&self, key: &str) -> Option<String> {
        let cache = self.cache.read().await;
        cache
            .get(key)
            .and_then(|entry| (entry.expires_at > Instant::now()).then(|| entry.phone.clone()))
    }

    async fn store(&self, key: &str, phone: &str) {
        let mut cache = self.cache.write().await;
        cache.retain(|_, entry| entry.expires_at > Instant::now());
        cache.insert(
            key.to_owned(),
            CacheEntry {
                phone: phone.to_owned(),
                expires_at: Instant::now() + self.ttl,
            },
        );
    }

    #[cfg(test)]
    async fn expire_for_test(&self, key: &str) {
        if let Some(entry) = self.cache.write().await.get_mut(key) {
            entry.expires_at = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .expect("instant in the past");
        }
    }
}

pub type SharedPhoneResolver = Arc<PhoneResolver>;

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    struct FakeLookup {
        connected: bool,
        registered: Vec<String>,
        fail: bool,
        /// When set, a registered hit comes back as a LID user with no phone JID.
        lid_primary: bool,
        calls: AtomicUsize,
        queries: Mutex<Vec<Vec<String>>>,
    }

    impl FakeLookup {
        fn registered(phones: &[&str]) -> Self {
            Self {
                connected: true,
                registered: phones.iter().map(|phone| (*phone).to_owned()).collect(),
                fail: false,
                lid_primary: false,
                calls: AtomicUsize::new(0),
                queries: Mutex::new(Vec::new()),
            }
        }

        fn registered_as_lid(phones: &[&str]) -> Self {
            Self {
                lid_primary: true,
                ..Self::registered(phones)
            }
        }

        fn failing() -> Self {
            Self {
                connected: true,
                registered: Vec::new(),
                fail: true,
                lid_primary: false,
                calls: AtomicUsize::new(0),
                queries: Mutex::new(Vec::new()),
            }
        }

        fn disconnected() -> Self {
            Self {
                connected: false,
                registered: Vec::new(),
                fail: false,
                lid_primary: false,
                calls: AtomicUsize::new(0),
                queries: Mutex::new(Vec::new()),
            }
        }

        fn queried(&self) -> Vec<Vec<String>> {
            self.queries.lock().expect("query lock").clone()
        }
    }

    impl PhoneLookup for FakeLookup {
        fn is_connected(&self) -> bool {
            self.connected
        }

        fn lookup(
            &self,
            phones: &[String],
        ) -> impl Future<Output = Result<Vec<LookupHit>, ()>> + Send {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.queries
                .lock()
                .expect("query lock")
                .push(phones.to_vec());
            let fail = self.fail;
            let lid_primary = self.lid_primary;
            let registered = self.registered.clone();
            let phones = phones.to_vec();
            async move {
                if fail {
                    return Err(());
                }
                Ok(phones
                    .into_iter()
                    .map(|phone| {
                        let is_registered = registered.iter().any(|known| known == &phone);
                        LookupHit {
                            queried: if lid_primary && is_registered {
                                "140535792717872".to_owned()
                            } else {
                                phone
                            },
                            is_registered,
                        }
                    })
                    .collect())
            }
        }
    }

    fn resolver() -> PhoneResolver {
        PhoneResolver::new(KeepNinthDigitDdds::default())
    }

    #[test]
    fn default_keep_ddds_are_eleven_through_twenty_eight() {
        let keep = parse_keep_ninth_digit_ddds(None).unwrap();
        assert!(keep.keeps(11));
        assert!(keep.keeps(19));
        assert!(keep.keeps(28));
        assert!(!keep.keeps(29));
        assert!(!keep.keeps(51));
        assert_eq!(keep, parse_keep_ninth_digit_ddds(Some("  ")).unwrap());
        assert_eq!(keep, parse_keep_ninth_digit_ddds(Some("11-28")).unwrap());
    }

    #[test]
    fn parse_keep_ddds_accepts_lists_and_ranges() {
        let keep = parse_keep_ninth_digit_ddds(Some("11, 21-22, 51")).unwrap();
        assert!(keep.keeps(11));
        assert!(keep.keeps(21));
        assert!(keep.keeps(22));
        assert!(keep.keeps(51));
        assert!(!keep.keeps(19));
        assert!(parse_keep_ninth_digit_ddds(Some("10")).is_err());
        assert!(parse_keep_ninth_digit_ddds(Some("28-11")).is_err());
        assert!(parse_keep_ninth_digit_ddds(Some("11,,12")).is_err());
        assert!(parse_keep_ninth_digit_ddds(Some("abc")).is_err());
    }

    #[test]
    fn brazil_mobile_variants_cover_both_forms() {
        let from_twelve = BrazilMobileVariants::from_digits("551133001448").unwrap();
        assert_eq!(from_twelve.with_ninth, "5511933001448");
        assert_eq!(from_twelve.without_ninth, "551133001448");
        assert_eq!(from_twelve.ddd, 11);

        let from_thirteen = BrazilMobileVariants::from_digits("5519997018499").unwrap();
        assert_eq!(from_thirteen.with_ninth, "5519997018499");
        assert_eq!(from_thirteen.without_ninth, "551997018499");
        assert_eq!(from_thirteen.ddd, 19);

        assert!(BrazilMobileVariants::from_digits("551132221111").is_some());
        assert!(BrazilMobileVariants::from_digits("14155552671").is_none());
        assert!(BrazilMobileVariants::from_digits("555199999999").is_some());
    }

    #[test]
    fn fallback_keeps_ninth_digit_for_ddd_eleven_to_twenty_eight() {
        let keep = KeepNinthDigitDdds::default();
        let sao_paulo = BrazilMobileVariants::from_digits("551133001448").unwrap();
        let campinas = BrazilMobileVariants::from_digits("551997018499").unwrap();
        let porto_alegre = BrazilMobileVariants::from_digits("555199999999").unwrap();
        assert_eq!(sao_paulo.fallback(&keep), "5511933001448");
        assert_eq!(campinas.fallback(&keep), "5519997018499");
        assert_eq!(porto_alegre.fallback(&keep), "555199999999");
    }

    #[tokio::test]
    async fn lookup_picks_the_variant_registered_with_ninth_digit() {
        let lookup = FakeLookup::registered(&["5511933001448"]);
        let resolved = resolver().resolve(&lookup, "551133001448").await.unwrap();
        assert_eq!(resolved, "5511933001448");
        assert_eq!(
            lookup.queried(),
            vec![
                vec!["5511933001448".to_owned()],
                vec!["551133001448".to_owned()]
            ]
        );
    }

    #[tokio::test]
    async fn lookup_picks_the_variant_registered_without_ninth_digit() {
        let lookup = FakeLookup::registered(&["555199999999"]);
        let resolved = resolver().resolve(&lookup, "555199999999").await.unwrap();
        assert_eq!(resolved, "555199999999");
    }

    #[tokio::test]
    async fn lookup_treats_lid_primary_result_as_the_queried_variant() {
        let lookup = FakeLookup::registered_as_lid(&["5511933001448"]);
        let resolved = resolver().resolve(&lookup, "551133001448").await.unwrap();
        assert_eq!(resolved, "5511933001448");
        assert_eq!(
            lookup.queried(),
            vec![
                vec!["5511933001448".to_owned()],
                vec!["551133001448".to_owned()]
            ]
        );
    }

    #[tokio::test]
    async fn lookup_errors_when_neither_variant_is_registered() {
        let lookup = FakeLookup::registered(&[]);
        let error = resolver()
            .resolve(&lookup, "551133001448")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            AppError::InvalidRequest("Phone number is not registered on WhatsApp")
        ));
    }

    #[tokio::test]
    async fn lookup_failure_falls_back_to_the_ddd_rule() {
        let lookup = FakeLookup::failing();
        let resolver = resolver();
        assert_eq!(
            resolver.resolve(&lookup, "551133001448").await.unwrap(),
            "5511933001448"
        );
        assert_eq!(
            resolver.resolve(&lookup, "551997018499").await.unwrap(),
            "5519997018499"
        );
        assert_eq!(
            resolver.resolve(&lookup, "555199999999").await.unwrap(),
            "555199999999"
        );
    }

    #[tokio::test]
    async fn disconnected_session_uses_the_ddd_fallback() {
        let lookup = FakeLookup::disconnected();
        let resolver = resolver();
        assert_eq!(
            resolver.resolve(&lookup, "551133001448").await.unwrap(),
            "5511933001448"
        );
        assert_eq!(lookup.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cache_hit_skips_a_second_lookup() {
        let lookup = FakeLookup::registered(&["5511933001448"]);
        let resolver = resolver();
        assert_eq!(
            resolver.resolve(&lookup, "551133001448").await.unwrap(),
            "5511933001448"
        );
        assert_eq!(
            resolver.resolve(&lookup, "5511933001448").await.unwrap(),
            "5511933001448"
        );
        assert_eq!(lookup.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn expired_cache_entry_looks_up_again() {
        let lookup = FakeLookup::registered(&["5511933001448"]);
        let resolver = resolver();
        resolver.resolve(&lookup, "551133001448").await.unwrap();
        resolver.expire_for_test("551133001448").await;
        resolver.resolve(&lookup, "551133001448").await.unwrap();
        assert_eq!(lookup.calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn foreign_number_is_looked_up_as_is() {
        let lookup = FakeLookup::registered(&["14155552671"]);
        let resolved = resolver().resolve(&lookup, "14155552671").await.unwrap();
        assert_eq!(resolved, "14155552671");
        assert_eq!(lookup.queried(), vec![vec!["14155552671".to_owned()]]);
    }

    #[tokio::test]
    async fn foreign_number_registered_as_lid_still_sends_the_queried_phone() {
        let lookup = FakeLookup::registered_as_lid(&["14155552671"]);
        let resolved = resolver().resolve(&lookup, "14155552671").await.unwrap();
        assert_eq!(resolved, "14155552671");
    }
}
