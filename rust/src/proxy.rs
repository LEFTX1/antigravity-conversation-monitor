use std::env;
use std::time::Duration;

fn normalize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let lower = scheme.to_ascii_lowercase();
        if lower == "socks5h" {
            return format!("socks5://{rest}");
        }
        if lower == "socks4a" {
            return format!("socks4://{rest}");
        }
    }
    trimmed.to_string()
}

pub fn parse_win_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return Some(if trimmed.contains("://") {
            normalize_proxy_url(trimmed)
        } else {
            format!("http://{trimmed}")
        });
    }
    let mut http_proxy: Option<String> = None;
    let mut socks_proxy: Option<String> = None;
    for part in trimmed.split(';') {
        let Some((scheme, addr)) = part.split_once('=') else {
            continue;
        };
        let scheme = scheme.trim().to_ascii_lowercase();
        let addr = addr.trim();
        if addr.is_empty() {
            continue;
        }
        if scheme == "https" {
            return Some(if addr.contains("://") {
                normalize_proxy_url(addr)
            } else {
                format!("http://{addr}")
            });
        } else if scheme == "http" {
            http_proxy = Some(if addr.contains("://") {
                normalize_proxy_url(addr)
            } else {
                format!("http://{addr}")
            });
        } else if scheme.starts_with("socks") && socks_proxy.is_none() {
            socks_proxy = Some(if addr.contains("://") {
                normalize_proxy_url(addr)
            } else {
                format!("socks5://{addr}")
            });
        }
    }
    http_proxy.or(socks_proxy)
}

#[cfg(windows)]
fn read_windows_system_proxy() -> Option<String> {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hKey: isize,
            lpSubKey: *const u16,
            ulOptions: u32,
            samDesired: u32,
            phkResult: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hKey: isize,
            lpValueName: *const u16,
            lpReserved: *mut u32,
            lpType: *mut u32,
            lpData: *mut u8,
            lpcbData: *mut u32,
        ) -> i32;
        fn RegCloseKey(hKey: isize) -> i32;
    }
    const HKEY_CURRENT_USER: isize = -0x7fff_ffff_isize;
    const KEY_READ: u32 = 0x20019;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut hkey: isize = 0;
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut enabled: u32 = 0;
        let mut enabled_len: u32 = std::mem::size_of::<u32>() as u32;
        let mut val_type: u32 = 0;
        let enable_name = to_wide("ProxyEnable");
        let rc_en = RegQueryValueExW(
            hkey,
            enable_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            (&mut enabled as *mut u32).cast::<u8>(),
            &mut enabled_len,
        );
        if rc_en != 0 || enabled == 0 {
            RegCloseKey(hkey);
            return None;
        }
        let server_name = to_wide("ProxyServer");
        let mut buf = vec![0u16; 512];
        let mut byte_len: u32 = (buf.len() * 2) as u32;
        let rc_srv = RegQueryValueExW(
            hkey,
            server_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut byte_len,
        );
        RegCloseKey(hkey);
        if rc_srv != 0 || byte_len < 2 {
            return None;
        }
        let u16_len = (byte_len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..u16_len]);
        parse_win_proxy_server(s.trim_end_matches('\0'))
    }
}

#[cfg(not(windows))]
fn read_windows_system_proxy() -> Option<String> {
    None
}

pub fn resolve_external_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(normalize_proxy_url(trimmed));
            }
        }
    }
    read_windows_system_proxy()
}

pub fn build_external_agent(timeout: Duration) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new().timeout(timeout);
    if let Some(proxy_str) = resolve_external_proxy() {
        if let Ok(proxy) = ureq::Proxy::new(&proxy_str) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build()
}
