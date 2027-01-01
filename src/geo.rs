use maxminddb::{Mmap, Reader, geoip2};
use std::{
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime},
};
use time::{Date, OffsetDateTime, UtcOffset};

pub type Place = (Option<String>, Option<String>, Option<String>);

/// GeoIP 查询,库文件可热替换;未配置路径或文件不存在时一律返回空。
pub struct Geo {
    pub path: Option<PathBuf>,
    pub source: Source,
    reader: RwLock<Option<Arc<Reader<Mmap>>>>,
}

impl Geo {
    pub fn new(path: Option<PathBuf>, source: Source) -> Self {
        let g = Geo { path, source, reader: RwLock::new(None) };
        g.reload();
        g
    }

    pub fn reload(&self) {
        let Some(p) = &self.path else { return };
        if !p.exists() {
            return;
        }
        // SAFETY: 库文件只会被 download() 以 rename 方式原子替换,不会原地截断。
        match unsafe { Reader::open_mmap(p) } {
            Ok(r) => {
                *self.reader.write().unwrap() = Some(Arc::new(r));
                crate::i18n::log_tr!(info, "GeoIP database loaded: {}", "GeoIP 库已加载: {}", p.display());
            }
            Err(e) => crate::i18n::log_tr!(warn, "cannot open the GeoIP database {}: {e}", "GeoIP 库无法打开 {}: {e}", p.display()),
        }
    }

    pub fn lookup(&self, ip: IpAddr) -> Place {
        let Some(r) = self.reader.read().unwrap().clone() else { return Default::default() };
        let Ok(res) = r.lookup(ip) else { return Default::default() };
        let Ok(Some(c)) = res.decode::<geoip2::City>() else { return Default::default() };
        let s = |v: Option<&str>| v.filter(|v| !v.is_empty()).map(String::from);
        (
            s(c.country.iso_code),
            s(c.subdivisions.first().and_then(|d| d.names.english)),
            s(c.city.names.english).map(|c| clean_city(&c)),
        )
    }

    /// 页脚署名:数据源和库的构建日期;没加载库时为空。库热替换后日期随之更新。
    pub fn credit_html(&self) -> String {
        let Some(r) = self.reader.read().unwrap().clone() else { return String::new() };
        let (name, url) = self.source.credit();
        drop(r);
        let date = self.build_date().map(|d| d.to_string()).unwrap_or_default();
        format!(r#" · <a href="{url}" target="_blank" rel="noopener">{name}</a> {date}"#)
    }

    /// The build date in the loaded database's metadata, in the source's time zone.
    fn build_date(&self) -> Option<Date> {
        let r = self.reader.read().unwrap().clone()?;
        let e = i64::try_from(r.metadata().build_epoch).ok()?;
        OffsetDateTime::from_unix_timestamp(e).ok().map(|t| t.to_offset(self.source.offset()).date())
    }

    /// Whether a newer database should be out: DB-IP publishes monthly, so a file older than 30 days is stale;
    /// IP2Location publishes on the 1st and 15th, so a database built before the latest of those dates is.
    fn due(&self) -> bool {
        match self.source {
            Source::DbIp => self.age().is_none_or(|a| a > Duration::from_secs(30 * 86400)),
            Source::Ip2Location { .. } => self.build_date().is_none_or(|b| ip2location_due(b, self.source.today())),
        }
    }

    /// How long to sleep when there is nothing to download before the next release can be out: until the next
    /// IP2Location release day (00:00 UTC+8), or until the DB-IP file turns 30 days old (the next month if that
    /// month's tries are used up).
    fn next_check(&self, now: OffsetDateTime) -> Duration {
        let today = now.to_offset(self.source.offset()).date();
        let at = match self.source {
            Source::Ip2Location { .. } => ip2location_next_release(today),
            Source::DbIp => match self.age() {
                Some(a) if a < Duration::from_secs(30 * 86400) => return Duration::from_secs(30 * 86400) - a + Duration::from_secs(60),
                _ => next_month(today),
            },
        };
        let at = at.midnight().assume_offset(self.source.offset());
        Duration::try_from(at - now).unwrap_or(Duration::ZERO)
    }

    fn age(&self) -> Option<Duration> {
        let m = std::fs::metadata(self.path.as_ref()?).ok()?.modified().ok()?;
        SystemTime::now().duration_since(m).ok()
    }
}

/// DB-IP 的城市名常带区县后缀,如 "San Francisco (South Beach)";去掉它,同一座城市才会合并成一项。
/// 换成 IP2Location 后新数据不带后缀,但旧数据和自备的 DB-IP 库仍需要。
pub fn clean_city(name: &str) -> String {
    match name.split_once(" (") {
        Some((head, _)) if !head.trim().is_empty() => head.trim().to_string(),
        _ => name.to_string(),
    }
}

/// 自动更新的数据源。IP2Location LITE 对中国城市准得多(DB-IP 会把大量运营商地址定到北京金融街),
/// 但下载要 token;没配 token 时退回无需注册的 DB-IP。
#[derive(Clone)]
pub enum Source {
    DbIp,
    Ip2Location { token: String },
}

impl Source {
    pub fn default_path(&self) -> &'static str {
        match self {
            Source::DbIp => "./dbip-city-lite.mmdb",
            Source::Ip2Location { .. } => "./ip2location-lite-db11.mmdb",
        }
    }

    /// The time zone the source dates its releases in: IP2Location is in Penang (UTC+8; the release of 15 December 2026
    /// was built at 04:21 that day there, 20:21 UTC on the 14th), DB-IP is taken as UTC.
    fn offset(&self) -> UtcOffset {
        match self {
            Source::DbIp => UtcOffset::UTC,
            Source::Ip2Location { .. } => UtcOffset::from_whole_seconds(8 * 3600).unwrap_or(UtcOffset::UTC),
        }
    }

    fn today(&self) -> Date {
        OffsetDateTime::now_utc().to_offset(self.offset()).date()
    }

    /// The release period `today` falls in: the latest IP2Location release day, or the month for DB-IP.
    fn period(&self, today: Date) -> Date {
        match self {
            Source::DbIp => today.replace_day(1).unwrap_or(today),
            Source::Ip2Location { .. } => ip2location_release(today),
        }
    }

    fn credit(&self) -> (&'static str, &'static str) {
        match self {
            Source::DbIp => ("DB-IP", "https://db-ip.com"),
            Source::Ip2Location { .. } => ("IP2Location LITE", "https://www.ip2location.com"),
        }
    }
}

/// Whether an IP2Location database built on `build` predates the latest release on or before `today` (both in UTC+8).
/// A build on the day before the release date still counts as that release, in case one is built late in the evening.
fn ip2location_due(build: Date, today: Date) -> bool {
    build < ip2location_release(today) - time::Duration::days(1)
}

/// The next IP2Location release date after `today`: the 15th of this month or the 1st of the next.
fn ip2location_next_release(today: Date) -> Date {
    if today.day() < 15 { today.replace_day(15).unwrap_or(today) } else { next_month(today) }
}

/// The 1st of the month after `today`.
fn next_month(today: Date) -> Date {
    let first = today.replace_day(1).unwrap_or(today);
    first.checked_add(time::Duration::days(31)).and_then(|d| d.replace_day(1).ok()).unwrap_or(today)
}

/// The latest IP2Location release date on or before `today`: the 15th or the 1st.
fn ip2location_release(today: Date) -> Date {
    today.replace_day(if today.day() >= 15 { 15 } else { 1 }).unwrap_or(today)
}

/// How often downloads are tried: at most every `GAP`, at most `MAX` times per release period, unless the file is missing.
/// A new release may not be up yet on its day, and a release that is late or dated unexpectedly must not make us
/// download again and again and use up the IP2Location download quota.
#[derive(Default)]
struct Tries {
    last: Option<Instant>,
    period: Option<Date>,
    n: u32,
}

impl Tries {
    const GAP: Duration = Duration::from_secs(6 * 3600);
    const MAX: u32 = 4;

    /// Whether to download now; counts the try if so.
    fn take(&mut self, now: Instant, period: Date, due: bool, missing: bool) -> bool {
        if self.period != Some(period) { (self.period, self.n) = (Some(period), 0); }
        let ok = (missing || (due && self.n < Self::MAX)) && self.last.is_none_or(|t| now.duration_since(t) >= Self::GAP);
        if ok { (self.last, self.n) = (Some(now), self.n + 1); }
        ok
    }

    /// Whether another try is allowed in this period, and if so, how long until it.
    fn retry_in(&self, now: Instant, due: bool, missing: bool) -> Option<Duration> {
        (missing || (due && self.n < Self::MAX)).then(|| self.last.map_or(Duration::ZERO, |t| Self::GAP.saturating_sub(now.duration_since(t))))
    }
}

/// 启动时库不存在则下载;有新库该出了(见 `Geo::due`)就下载,次数受 `Tries` 限制;已是最新(或这一期的次数用完)
/// 就一直睡到下一期能出来的时候(`Geo::next_check`)。
pub async fn auto_update(geo: Arc<Geo>) {
    let mut tries = Tries::default();
    loop {
        let missing = geo.path.as_ref().is_none_or(|p| !p.exists());
        if tries.take(Instant::now(), geo.source.period(geo.source.today()), geo.due(), missing) {
            let (path, source) = (geo.path.clone().unwrap(), geo.source.clone());
            let res = tokio::task::spawn_blocking(move || match &source {
                Source::DbIp => download_dbip(&path),
                Source::Ip2Location { token } => download_ip2location(token, &path),
            });
            match res.await {
                Ok(Ok(())) => geo.reload(),
                Ok(Err(e)) => crate::i18n::log_tr!(warn, "GeoIP download failed: {e}", "GeoIP 下载失败: {e}"),
                Err(e) => crate::i18n::log_tr!(warn, "GeoIP download task error: {e}", "GeoIP 下载任务异常: {e}"),
            }
        }
        let missing = geo.path.as_ref().is_none_or(|p| !p.exists());
        let wait = tries.retry_in(Instant::now(), geo.due(), missing).unwrap_or_else(|| geo.next_check(OffsetDateTime::now_utc()));
        let wait = wait.max(Duration::from_secs(60)); // a clock at a boundary cannot spin the loop
        let next = (OffsetDateTime::now_utc() + wait).to_offset(geo.source.offset());
        let next = format!("{} {:02}:{:02} UTC{}", next.date(), next.hour(), next.minute(), if next.offset().is_utc() { String::new() } else { format!("+{}", next.offset().whole_hours()) });
        crate::i18n::log_tr!(info, "next GeoIP check: {next}", "下次检查 GeoIP 库: {next}");
        tokio::time::sleep(wait).await;
    }
}

fn download_dbip(path: &Path) -> io::Result<()> {
    let now = OffsetDateTime::now_utc();
    let (y, m) = (now.year(), now.month() as u8);
    let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    // 当月文件可能还没发布,回退到上个月
    let mut last_err = io::Error::other("no candidate");
    for (y, m) in [(y, m), (py, pm)] {
        let url = format!("https://download.db-ip.com/free/dbip-city-lite-{y}-{m:02}.mmdb.gz");
        match fetch_gz(&url, path) {
            Ok(()) => {
                crate::i18n::log_tr!(info, "GeoIP database updated: {url}", "GeoIP 库已更新: {url}");
                return Ok(());
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn fetch_gz(url: &str, dest: &Path) -> io::Result<()> {
    let resp = ureq::get(url).call().map_err(io::Error::other)?;
    let mut gz = flate2::read::GzDecoder::new(resp.into_body().into_reader());
    let tmp = dest.with_extension("tmp");
    io::copy(&mut gz, &mut std::fs::File::create(&tmp)?)?;
    install(&tmp, dest)
}

/// IP2Location LITE DB11 的 MMDB 版(字段与 GeoLite2-City 相同,含 IPv6),压缩包里还有许可证和说明。
fn download_ip2location(token: &str, dest: &Path) -> io::Result<()> {
    let url = format!("https://www.ip2location.com/download/?token={token}&file=DB11LITEMMDB");
    // 错误信息里可能带 URL,换成不含 token 的说法
    let resp = ureq::get(&url).call().map_err(|e| io::Error::other(format!("ip2location.com: {}", e.to_string().replace(token, "***"))))?;
    let zip_tmp = dest.with_extension("zip.tmp");
    io::copy(&mut resp.into_body().into_reader(), &mut std::fs::File::create(&zip_tmp)?)?;
    let tmp = dest.with_extension("tmp");
    let res = extract_mmdb(&zip_tmp, &tmp).and_then(|()| install(&tmp, dest));
    let _ = std::fs::remove_file(&zip_tmp);
    res?;
    crate::i18n::log_tr!(info, "GeoIP database updated: IP2Location LITE DB11", "GeoIP 库已更新: IP2Location LITE DB11");
    Ok(())
}

/// token 无效或超过下载次数时,对方返回的是一段文字而不是 zip,打开失败时把开头几行带进错误信息。
fn extract_mmdb(zip_path: &Path, out: &Path) -> io::Result<()> {
    let mut z = match zip::ZipArchive::new(std::fs::File::open(zip_path)?) {
        Ok(z) => z,
        Err(_) => {
            let body = std::fs::read(zip_path).unwrap_or_default();
            let head: String = String::from_utf8_lossy(&body[..body.len().min(200)]).split_whitespace().collect::<Vec<_>>().join(" ");
            return Err(io::Error::other(format!("not a zip file (bad token or download limit reached?): {head}")));
        }
    };
    let name = z.file_names().filter_map(Result::ok).find(|n| n.to_ascii_lowercase().ends_with(".mmdb")).map(String::from).ok_or_else(|| io::Error::other("no .mmdb in the zip"))?;
    io::copy(&mut z.by_name(&name).map_err(io::Error::other)?, &mut std::fs::File::create(out)?)?;
    Ok(())
}

/// 先确认能打开再原子替换。
fn install(tmp: &Path, dest: &Path) -> io::Result<()> {
    if let Err(e) = Reader::open_readfile(tmp) {
        let _ = std::fs::remove_file(tmp);
        return Err(io::Error::other(e));
    }
    std::fs::rename(tmp, dest)
}

#[cfg(test)]
mod tests {
    use super::{Geo, Source, Tries, clean_city, ip2location_due, ip2location_next_release};
    use std::time::{Duration, Instant};
    use time::{Date, Month};

    fn d(m: u8, day: u8) -> Date {
        let (y, m) = if m > 12 { (2027, m - 12) } else { (2026, m) };
        Date::from_calendar_date(y, Month::try_from(m).unwrap(), day).unwrap()
    }

    #[test]
    fn ip2location_is_due_after_each_1st_and_15th() {
        // the release of 15 December (built on the 15th, UTC+8) is current until the 1st
        assert!(!ip2location_due(d(12, 15), d(12, 15)));
        assert!(!ip2location_due(d(12, 15), d(12, 31)));
        // the 1 January release is out: due, until a build from 31 December or later is loaded
        assert!(ip2location_due(d(12, 15), d(13, 1)));
        assert!(ip2location_due(d(12, 30), d(13, 1)));
        assert!(!ip2location_due(d(12, 31), d(13, 1)));
        assert!(!ip2location_due(d(13, 1), d(13, 14)));
        assert!(ip2location_due(d(13, 1), d(13, 15)));
        assert!(!ip2location_due(d(13, 15), d(13, 31)));
        // across a month end and a long-unupdated database
        assert!(ip2location_due(d(13, 15), d(14, 1)));
        assert!(ip2location_due(d(6, 1), d(12, 20)));
    }

    #[test]
    fn sleeps_until_the_next_release_in_utc_plus_8() {
        assert_eq!(ip2location_next_release(d(12, 15)), d(13, 1));
        assert_eq!(ip2location_next_release(d(12, 31)), d(13, 1));
        assert_eq!(ip2location_next_release(d(13, 1)), d(13, 15));
        assert_eq!(ip2location_next_release(d(13, 14)), d(13, 15));
        assert_eq!(ip2location_next_release(d(14, 20)), Date::from_calendar_date(2027, Month::March, 1).unwrap());
        let g = Geo::new(None, Source::Ip2Location { token: String::new() });
        let at = |s: &str| time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).unwrap();
        // 2 January 10:00 UTC+8 -> 15 January 00:00 UTC+8, i.e. 14 January 16:00 UTC
        assert_eq!(g.next_check(at("2027-01-02T02:00:00Z")), Duration::from_secs((12 * 24 + 14) * 3600));
        // 14 January 17:00 UTC is already the 15th in UTC+8: the next release is 1 February
        assert_eq!(g.next_check(at("2027-01-14T17:00:00Z")), Duration::from_secs((16 * 24 + 23) * 3600));
    }

    #[test]
    fn retries_come_after_the_gap_and_stop_at_the_cap() {
        let (t0, h) = (Instant::now(), |n: u64| Duration::from_secs(n * 3600));
        let mut t = Tries::default();
        assert_eq!(t.retry_in(t0, false, false), None, "nothing due: sleep until the next release");
        assert_eq!(t.retry_in(t0, true, false), Some(Duration::ZERO));
        assert!(t.take(t0, d(13, 1), true, false));
        assert_eq!(t.retry_in(t0 + h(1), true, false), Some(h(5)));
        for i in 1..4 { assert!(t.take(t0 + h(6 * i), d(13, 1), true, false)); }
        assert_eq!(t.retry_in(t0 + h(19), true, false), None, "4 tries used: wait for the next release");
        assert_eq!(t.retry_in(t0 + h(19), true, true), Some(h(5)), "a missing file keeps being retried");
    }

    #[test]
    fn downloads_are_spaced_and_capped_per_release() {
        let (t0, h) = (Instant::now(), |n: u64| Duration::from_secs(n * 3600));
        let mut t = Tries::default();
        assert!(!t.take(t0, d(12, 15), false, false), "nothing to do");
        assert!(t.take(t0, d(13, 1), true, false), "a new release is due");
        assert!(!t.take(t0 + h(1), d(13, 1), true, false), "not again within 6 hours");
        assert!(t.take(t0 + h(6), d(13, 1), true, false));
        assert!(t.take(t0 + h(12), d(13, 1), true, false));
        assert!(t.take(t0 + h(18), d(13, 1), true, false));
        assert!(!t.take(t0 + h(24), d(13, 1), true, false), "at most 4 tries per release");
        assert!(t.take(t0 + h(48), d(13, 1), true, true), "a missing file is always fetched");
        assert!(t.take(t0 + h(24 * 14), d(13, 15), true, false), "the next release starts over");
    }

    #[test]
    fn strips_district_suffix() {
        assert_eq!(clean_city("San Francisco (South Beach)"), "San Francisco");
        assert_eq!(clean_city("Amsterdam (Amsterdam-Centrum)"), "Amsterdam");
        assert_eq!(clean_city("Jinrongjie (Xicheng District)"), "Jinrongjie");
        assert_eq!(clean_city("Jinan"), "Jinan");
        assert_eq!(clean_city("(Odd)"), "(Odd)");
        assert_eq!(clean_city(" (x)"), " (x)");
    }
}
