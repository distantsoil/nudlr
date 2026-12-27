use std::{
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Client, Response, StatusCode, Url,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

pub const PAGE: usize = 50;

pub struct Session {
    base: Url,
    authorization: HeaderValue,
    client: Client,
}

#[derive(Deserialize)]
struct Identity {
    authenticated: bool,
    user: User,
}

#[derive(Deserialize)]
struct User {
    capabilities: Vec<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Package {
    pub id: String,
    model: String,
    version: String,
    name: Option<String>,
    released: Option<String>,
    bytes: u64,
    pub complete: bool,
    #[serde(default, skip_serializing)]
    origin: serde_json::Value,
}

#[derive(Serialize)]
pub struct Search {
    pub packages: Vec<Package>,
    pub more: bool,
}

#[derive(Deserialize)]
struct Clients {
    available: bool,
    files: Vec<ClientFile>,
}

#[derive(Deserialize)]
pub struct ClientFile {
    os: String,
    arch: String,
    pub name: String,
    size: u64,
    sha256: String,
}

fn server(input: &str) -> Result<Url> {
    let input = input.trim();
    let https;
    let url = Url::parse(if input.contains("://") {
        input
    } else {
        https = format!("https://{input}");
        &https
    })
    .ok()
    .context("Enter an archive hostname or HTTPS origin.")?;
    ensure!(
        url.scheme() == "https"
            && url.has_host()
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Enter an HTTPS archive origin with no credentials, path, query or fragment."
    );
    Ok(url)
}

fn transport() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?)
}

impl Session {
    pub async fn connect(host: &str, token: &str) -> Result<(Self, bool)> {
        let base = server(host)?;
        ensure!(
            !token.is_empty() && token.len() <= 4096 && token.bytes().all(|b| b.is_ascii_graphic()),
            "Enter a valid archive API token."
        );
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))?;
        authorization.set_sensitive(true);
        let session = Self {
            base,
            authorization,
            client: transport()?,
        };
        let identity: Identity = session.json("api/auth/me", &[]).await?;
        ensure!(
            identity.authenticated,
            "The archive rejected the API token."
        );
        Ok((
            session,
            identity
                .user
                .capabilities
                .iter()
                .any(|item| item == "download"),
        ))
    }

    pub fn origin(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Response> {
        let url = self.base.join(path)?;
        let response = self
            .client
            .get(url)
            .query(query)
            .header(AUTHORIZATION, self.authorization.clone())
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Could not reach the archive over HTTPS."))?;
        match response.status() {
            StatusCode::OK => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                bail!("The archive refused access. Check the token and its permissions.")
            }
            StatusCode::SERVICE_UNAVAILABLE => bail!(
                "The archive is temporarily unavailable or out of bandwidth. Try again later."
            ),
            status if status.is_redirection() => bail!(
                "The archive redirected this request. Check the server address; the token was not forwarded."
            ),
            status => bail!("The archive returned HTTP {}.", status.as_u16()),
        }
    }

    async fn json<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let mut response = self.get(path, query).await?;
        let mut content = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Could not read the archive response."))?
        {
            ensure!(
                content.len() + chunk.len() <= 1024 * 1024,
                "The archive response is too large."
            );
            content.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&content)
            .map_err(|_| anyhow::anyhow!("The archive returned an unexpected response."))
    }

    pub async fn search(
        &self,
        brand: &str,
        region: &str,
        query: &str,
        offset: usize,
    ) -> Result<Search> {
        let mut packages: Vec<Package> = self
            .json(
                "api/v1/packages",
                &[
                    ("brand", brand),
                    ("region", region),
                    ("q", query),
                    ("limit", &PAGE.to_string()),
                    ("offset", &offset.to_string()),
                ],
            )
            .await?;
        ensure!(
            packages.len() <= PAGE,
            "The archive did not honor the page size."
        );
        let more = packages.len() == PAGE;
        packages.retain(|p| p.origin.is_null());
        Ok(Search { packages, more })
    }

    pub async fn stock_tar(&self, id: &str) -> Result<Response> {
        self.get("api/v1/tar", &[("id", id)]).await
    }

    pub async fn platform_client(&self) -> Result<ClientFile> {
        let clients: Clients = self.json("api/v1/client", &[]).await?;
        ensure!(
            clients.available,
            "This archive does not offer a command-line client."
        );
        let os = if cfg!(target_os = "macos") {
            "darwin"
        } else {
            std::env::consts::OS
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let expected = format!("nudl-browser-client-{os}-{arch}{suffix}");
        let mut files = clients
            .files
            .into_iter()
            .filter(|f| f.os == os && f.arch == arch && f.name == expected);
        let file = files
            .next()
            .context("The archive does not offer a client for this OS and CPU.")?;
        ensure!(
            files.next().is_none()
                && file.size > 0
                && file.size <= 128 * 1024 * 1024
                && file.sha256.len() == 64
                && file.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "The archive client manifest has an invalid size or checksum."
        );
        Ok(file)
    }

    pub async fn client_binary(&self, file: &ClientFile) -> Result<Response> {
        self.get(&format!("api/v1/client/{}", file.name), &[]).await
    }
}

pub fn tar_name(id: &str) -> String {
    let slug = id.replace('/', "-");
    if slug.is_empty()
        || slug.len() > 160
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return "archive-firmware.tar".into();
    }
    format!("archive-{slug}.tar")
}

pub async fn save(
    mut response: Response,
    destination: &Path,
    client: Option<&ClientFile>,
    cancel: &CancellationToken,
    mut progress: impl FnMut(u64, u64),
) -> Result<()> {
    let length = response
        .content_length()
        .filter(|&n| n > 0)
        .context("The archive did not send the download size.")?;
    ensure!(
        !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/") || v.starts_with("application/json")),
        "The archive sent a page instead of a download."
    );
    ensure!(
        client.is_none_or(|file| file.size == length),
        "The download size does not match the client manifest."
    );
    let parent = destination
        .parent()
        .context("Choose a destination folder.")?;
    ensure!(
        !destination.exists(),
        "Choose a new filename. Existing files are not overwritten."
    );
    ensure!(
        fs2::available_space(parent)? >= length,
        "Not enough free space for this download."
    );
    let (file, temp) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    let mut output = BufWriter::with_capacity(256 * 1024, tokio::fs::File::from_std(file));
    let mut digest = client.map(|_| Sha256::new());
    let mut received = 0u64;
    let mut updated = Instant::now();
    progress(0, length);
    while let Some(chunk) = tokio::select! {
        _ = cancel.cancelled() => bail!("Stopped."),
        chunk = response.chunk() => chunk.map_err(|_| anyhow::anyhow!("The archive download was interrupted."))?,
    } {
        received += chunk.len() as u64;
        ensure!(
            received <= length,
            "The archive sent more bytes than expected."
        );
        output.write_all(&chunk).await?;
        if let Some(digest) = digest.as_mut() {
            digest.update(&chunk);
        }
        if updated.elapsed() >= Duration::from_millis(400) || received == length {
            progress(received, length);
            updated = Instant::now();
        }
    }
    ensure!(received == length, "The archive download was incomplete.");
    if let Some((digest, file)) = digest.zip(client) {
        ensure!(
            file.sha256
                .eq_ignore_ascii_case(&format!("{:x}", digest.finalize())),
            "The client download did not match the server’s checksum."
        );
    }
    output.flush().await?;
    output.into_inner().sync_all().await?;
    ensure!(!cancel.is_cancelled(), "Stopped.");
    temp.persist_noclobber(destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    fn fixture(
        status: &str,
        headers: &str,
        body: &[u8],
    ) -> Result<(Session, thread::JoinHandle<String>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let mut response =
            format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n").into_bytes();
        response.extend_from_slice(body);
        let thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(&stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            stream.write_all(&response).unwrap();
            request
        });
        Ok((
            Session {
                base,
                authorization: HeaderValue::from_static("Bearer fixture"),
                client: transport()?,
            },
            thread,
        ))
    }

    #[test]
    fn accepts_only_https_origins_and_uses_safe_tar_names() -> Result<()> {
        assert_eq!(
            server("archive.example.com")?.as_str(),
            "https://archive.example.com/"
        );
        assert_eq!(
            server("https://archive.example.com:8443/")?.port(),
            Some(8443)
        );
        for value in [
            "http://archive.example.com",
            "https://user:password@archive.example.com",
            "https://archive.example.com/subpath",
            "https://archive.example.com?token=value",
            "https://archive.example.com/#fragment",
        ] {
            assert!(server(value).is_err(), "accepted {value}");
        }
        assert_eq!(tar_name("kia/US/EV6/v1"), "archive-kia-US-EV6-v1.tar");
        assert_eq!(tar_name("../escape\\file"), "archive-firmware.tar");
        Ok(())
    }

    #[tokio::test]
    async fn search_authenticates_only_to_the_chosen_origin_and_filters_imports() -> Result<()> {
        let body = br#"[{"id":"kia/US/EV6/stock","model":"EV6","version":"stock","bytes":512,"complete":true},{"id":"kia/US/EV6/import","model":"EV6","version":"import","bytes":512,"complete":true,"origin":{"source":"import"}}]"#;
        let (session, request) = fixture(
            "200 OK",
            &format!("Content-Length: {}\r\n", body.len()),
            body,
        )?;
        let search = session.search("kia", "US", "EV6 + 2026", 50).await?;
        assert_eq!(
            search
                .packages
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["kia/US/EV6/stock"]
        );
        let request = request.join().unwrap();
        assert!(request.starts_with(
            "GET /api/v1/packages?brand=kia&region=US&q=EV6+%2B+2026&limit=50&offset=50 "
        ));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("\r\nauthorization: bearer fixture\r\n")
        );

        let (redirect, request) = fixture(
            "302 Found",
            "Location: http://127.0.0.1:1/\r\nContent-Length: 0\r\n",
            b"",
        )?;
        let result = redirect.search("", "", "", 0).await;
        assert!(matches!(result, Err(error) if error.to_string().contains("was not forwarded")));
        request.join().unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn saves_complete_archive_without_overwriting_and_discards_unfinished_or_corrupt_downloads()
    -> Result<()> {
        let folder = tempfile::tempdir()?;
        let destination = folder.path().join("firmware.tar");
        for (size, bytes, cancel, checksum, success) in [
            (4, b"data", false, None, true),
            (4, b"next", false, None, false),
            (8, b"data", false, None, false),
            (4, b"data", true, None, false),
            (4, b"data", false, Some("0".repeat(64)), false),
        ] {
            let (session, request) = fixture(
                "200 OK",
                &format!("Content-Length: {size}\r\nContent-Type: application/octet-stream\r\n"),
                bytes,
            )?;
            let target = if size == 8 || cancel || checksum.is_some() {
                folder.path().join("incomplete.tar")
            } else {
                destination.clone()
            };
            let response = session.stock_tar("kia/US/EV6/stock").await?;
            let token = CancellationToken::new();
            if cancel {
                token.cancel();
            }
            let client = checksum.map(|sha256| ClientFile {
                os: String::new(),
                arch: String::new(),
                name: String::new(),
                size,
                sha256,
            });
            assert_eq!(
                save(response, &target, client.as_ref(), &token, |_, _| {})
                    .await
                    .is_ok(),
                success
            );
            assert!(
                request
                    .join()
                    .unwrap()
                    .starts_with("GET /api/v1/tar?id=kia%2FUS%2FEV6%2Fstock ")
            );
        }
        assert_eq!(std::fs::read(&destination)?, b"data");
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 1);
        Ok(())
    }
}
