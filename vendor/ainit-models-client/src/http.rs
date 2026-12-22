//! A GET with WinHTTP, for the description of a release, its signatures and its installer.
//! Redirects are not followed: files must come from where the signed description says. Plain HTTP
//! goes only to this computer, for tests.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, w};

use crate::install::Failure;
use crate::win::wide;

/// A handle of WinHTTP, closed when dropped.
struct Internet(*mut c_void);

impl Internet {
    fn new(raw: *mut c_void, what: &str) -> Result<Internet, Failure> {
        if raw.is_null() {
            Err(Failure::Offline(format!(
                "{what}: {}",
                std::io::Error::last_os_error()
            )))
        } else {
            Ok(Internet(raw))
        }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's own and is closed once.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Where a URL leads: `https://host[:port]/path`, or `http://` to this computer.
struct Place {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

fn place(url: &str, port: Option<u16>) -> Result<Place, Failure> {
    let refused = || Failure::Forged(format!("{url} isn't an address to download from"));
    let (secure, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(refused());
    };
    let (authority, path) = rest.split_at(rest.find('/').ok_or_else(refused)?);
    let (host, given_port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse().map_err(|_| refused())?)),
        None => (authority, None),
    };
    if host.is_empty() || (!secure && host != "127.0.0.1" && host != "localhost") {
        return Err(refused());
    }
    Ok(Place {
        secure,
        host: host.to_owned(),
        port: port.or(given_port).unwrap_or(if secure { 443 } else { 80 }),
        path: path.to_owned(),
    })
}

/// What WinHTTP says went wrong: its codes have no words in Windows' own list of them.
fn said(error: &windows::core::Error) -> String {
    let words = error.message();
    if words.is_empty() {
        format!("error {} of WinHTTP", error.code().0 & 0xFFFF)
    } else {
        words
    }
}

/// Downloads `url` piece by piece into `take`, at most `most` bytes. `port` puts a test server's
/// port in place of the address's own. Stops when `stopped` is set.
pub(crate) fn get(
    url: &str,
    port: Option<u16>,
    most: u64,
    stopped: &AtomicBool,
    take: &mut dyn FnMut(&[u8]) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let place = place(url, port)?;
    let offline = |what: &str, error: windows::core::Error| {
        Failure::Offline(format!("{what}: {}", said(&error)))
    };
    // SAFETY: the strings are literals or end with their zeros and live through the calls; each
    // handle is closed after the ones made from it.
    unsafe {
        let session = Internet::new(
            WinHttpOpen(
                w!("ainit-models-client"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "WinHttpOpen",
        )?;
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000);
        let host = wide(&place.host);
        let connection = Internet::new(
            WinHttpConnect(session.0, PCWSTR(host.as_ptr()), place.port, 0),
            "WinHttpConnect",
        )?;
        let path = wide(&place.path);
        let flags = if place.secure {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = Internet::new(
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                null(),
                flags,
            ),
            "WinHttpOpenRequest",
        )?;
        let no_redirects = WINHTTP_DISABLE_REDIRECTS.to_ne_bytes();
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&no_redirects),
        )
        .map_err(|error| offline("WinHttpSetOption", error))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)
            .and_then(|()| WinHttpReceiveResponse(request.0, null_mut()))
            .map_err(|error| offline(url, error))?;
        let mut status = 0_u32;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            null_mut(),
        )
        .map_err(|error| offline("WinHttpQueryHeaders", error))?;
        if status != 200 {
            return Err(Failure::Server(status as u16));
        }
        let mut buffer = vec![0_u8; 64 << 10];
        let mut total = 0_u64;
        loop {
            if stopped.load(Ordering::Relaxed) {
                return Err(Failure::Stopped);
            }
            let mut read = 0_u32;
            WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut read,
            )
            .map_err(|error| offline(url, error))?;
            if read == 0 {
                return Ok(());
            }
            total += u64::from(read);
            if total > most {
                return Err(Failure::Forged(format!(
                    "{url} is bigger than {most} bytes"
                )));
            }
            take(&buffer[..read as usize])?;
        }
    }
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;

    /// Over the network: run with `--ignored`. The description of the blocks model, published
    /// on models.ainit.tech with its sum known.
    #[test]
    #[ignore = "needs the network"]
    fn a_file_comes_over_https_whole() {
        let mut hash = Sha256::new();
        let mut size = 0;
        get(
            "https://models.ainit.tech/download/models/ainitshot-blocks/0.10-alpha/model.json",
            None,
            64 << 10,
            &AtomicBool::new(false),
            &mut |piece| {
                hash.update(piece);
                size += piece.len();
                Ok(())
            },
        )
        .unwrap();
        let sum: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(size, 483);
        assert_eq!(
            sum,
            "6899a16520a6ffa03bbd6cc151e467d03bb3684b69ddca88b97b1e9ec8f22733"
        );
        let mut nothing = Vec::new();
        let missing = get(
            "https://models.ainit.tech/download/no-such-file",
            None,
            64 << 10,
            &AtomicBool::new(false),
            &mut |piece| {
                nothing.extend_from_slice(piece);
                Ok(())
            },
        );
        assert_eq!(missing, Err(Failure::Server(404)));
    }

    #[test]
    fn addresses_are_read_and_plain_http_goes_only_here() {
        let official = place("https://models.ainit.tech/download/latest.json", None).unwrap();
        assert!(official.secure);
        assert_eq!(
            (
                official.host.as_str(),
                official.port,
                official.path.as_str()
            ),
            ("models.ainit.tech", 443, "/download/latest.json")
        );
        let here = place("http://127.0.0.1/download/latest.json", Some(8123)).unwrap();
        assert_eq!((here.port, here.secure), (8123, false));
        for refused in [
            "http://models.ainit.tech/download/latest.json",
            "ftp://models.ainit.tech/x",
            "https://models.ainit.tech",
            "https://:443/x",
        ] {
            assert!(place(refused, None).is_err(), "{refused}");
        }
    }
}
