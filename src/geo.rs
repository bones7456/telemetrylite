use maxminddb::{Mmap, Reader, geoip2};
use std::{
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};
use time::OffsetDateTime;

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
        let date = i64::try_from(r.metadata().build_epoch).ok().and_then(|e| OffsetDateTime::from_unix_timestamp(e).ok()).map(|t| t.date().to_string()).unwrap_or_default();
        format!(r#" · <a href="{url}" target="_blank" rel="noopener">{name}</a> {date}"#)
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

    fn credit(&self) -> (&'static str, &'static str) {
        match self {
            Source::DbIp => ("DB-IP", "https://db-ip.com"),
            Source::Ip2Location { .. } => ("IP2Location LITE", "https://www.ip2location.com"),
        }
    }
}

/// 启动时库不存在则下载,之后每天检查一次,超过 30 天就更新(两家都是每月发布)。
pub async fn auto_update(geo: Arc<Geo>) {
    loop {
        if geo.age().is_none_or(|a| a > Duration::from_secs(30 * 86400)) {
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
        tokio::time::sleep(Duration::from_secs(86400)).await;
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
    use super::clean_city;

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
