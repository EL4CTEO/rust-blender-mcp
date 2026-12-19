//! Meshy generation tasks and their downloaded GLB models.

use super::{agent, auth_agent, check_model_refs, download_with, valid_id};
use anyhow::{Context, anyhow, bail};
use bmcp_proto::app_dir;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use ureq::http::Response;

const API: &str = "https://api.meshy.ai";
const POLL_INTERVAL: Duration = Duration::from_secs(5);
const POLL_TIMEOUT: Duration = Duration::from_secs(600);

pub enum Input {
    Text {
        prompt: String,
        negative_prompt: Option<String>,
    },
    Image {
        image_url: String,
        should_texture: bool,
    },
}

pub struct Model {
    pub id: String,
    pub path: PathBuf,
}

struct Client<'a> {
    base: &'a str,
    key: &'a str,
    auth: &'a ureq::Agent,
    download: &'a ureq::Agent,
    cache: PathBuf,
    interval: Duration,
    timeout: Duration,
}

pub fn generate(key: &str, input: Input) -> anyhow::Result<Model> {
    Client::new(key).generate(input)
}

impl<'a> Client<'a> {
    fn new(key: &'a str) -> Self {
        Self {
            base: API,
            key,
            auth: auth_agent(),
            download: agent(),
            cache: app_dir().join("assets").join("meshy"),
            interval: POLL_INTERVAL,
            timeout: POLL_TIMEOUT,
        }
    }

    fn generate(&self, input: Input) -> anyhow::Result<Model> {
        let (endpoint, body) = match input {
            Input::Text {
                prompt,
                negative_prompt,
            } => {
                let mut body = json!({"mode": "preview", "prompt": prompt, "ai_model": "latest"});
                if let Some(negative) = negative_prompt {
                    body["negative_prompt"] = json!(negative);
                }
                ("text-to-3d", body)
            }
            Input::Image {
                image_url,
                should_texture,
            } => {
                let mut body = json!({
                    "image_url": image_url,
                    "ai_model": "latest",
                    "should_texture": should_texture,
                });
                if should_texture {
                    body["texture_model"] = json!("meshy-7");
                }
                ("image-to-3d", body)
            }
        };
        let endpoint = format!("/openapi/v2/{endpoint}");
        let response = self
            .auth
            .post(format!("{}{endpoint}", self.base))
            .header("Authorization", &*format!("Bearer {}", self.key))
            .header("Content-Type", "application/json")
            .send(body.to_string());
        let task = read_json(response).context("Submitting Meshy task")?;
        let id = task["result"]
            .as_str()
            .or_else(|| task["id"].as_str())
            .ok_or_else(|| anyhow!("Meshy did not return a task ID"))?;
        valid_id(id, "Meshy task ID").map_err(|_| anyhow!("Meshy returned an invalid task ID"))?;

        let mut route = format!("{endpoint}/{id}");
        let unified_route = format!("/openapi/v2/tasks/{id}");
        let deadline = Instant::now() + self.timeout;
        let timeout_error = || anyhow!("Meshy task {id} timed out");
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|time| !time.is_zero())
                .ok_or_else(timeout_error)?;
            let response = self.get(&route, remaining);
            if route != unified_route
                && matches!(response, Err(ureq::Error::StatusCode(404 | 405 | 410)))
            {
                route = unified_route.clone();
                continue;
            }
            let task = read_json(response).with_context(|| format!("Polling Meshy task {id}"))?;
            match task["status"].as_str() {
                Some("SUCCEEDED") => {
                    let path = self.cache.join(format!("{id}.glb"));
                    if !path.is_file() {
                        let url = task
                            .pointer("/model_urls/glb")
                            .or_else(|| task.pointer("/output/model_urls/glb"))
                            .and_then(Value::as_str)
                            .filter(|url| !url.is_empty())
                            .ok_or_else(|| {
                                anyhow!("Meshy task {id} succeeded but returned no GLB")
                            })?;
                        download_with(&path, None, || checked(self.download.get(url).call()))
                            .with_context(|| format!("Downloading GLB for Meshy task {id}"))?;
                    }
                    check_model_refs(&path).map_err(|_| {
                        anyhow!(
                            "Meshy task {id} returned an invalid GLB or external file references"
                        )
                    })?;
                    return Ok(Model {
                        id: id.into(),
                        path,
                    });
                }
                Some("FAILED") => {
                    bail!("Meshy task {id} failed. Check the task in Meshy for details.")
                }
                Some("CANCELED") => bail!("Meshy task {id} was canceled."),
                Some("PENDING" | "IN_PROGRESS") => {
                    std::thread::sleep(
                        self.interval
                            .min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                _ => bail!("Meshy task {id} returned an unknown status."),
            }
        }
    }

    fn get(&self, route: &str, timeout: Duration) -> Result<Response<ureq::Body>, ureq::Error> {
        self.auth
            .get(format!("{}{route}", self.base))
            .header("Authorization", &*format!("Bearer {}", self.key))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
    }
}

fn status_error(status: u16) -> anyhow::Error {
    let reason = match status {
        401 => "invalid API key; check BMCP_MESHY_API_KEY",
        402 => "not enough Meshy credits",
        403 => "access denied; check your Meshy API key and plan",
        429 => "rate limit exceeded; wait before retrying",
        300..=399 => "redirect refused",
        _ => "request failed",
    };
    anyhow!("Meshy HTTP {status}: {reason}")
}

fn checked(
    response: Result<Response<ureq::Body>, ureq::Error>,
) -> anyhow::Result<Response<ureq::Body>> {
    match response {
        Ok(response) if response.status().is_success() => Ok(response),
        Ok(response) => Err(status_error(response.status().as_u16())),
        Err(ureq::Error::StatusCode(status)) => Err(status_error(status)),
        Err(ureq::Error::Timeout(_)) => bail!("Meshy request timed out"),
        Err(_) => bail!("Could not reach Meshy; check your network connection."),
    }
}

fn read_json(response: Result<Response<ureq::Body>, ureq::Error>) -> anyhow::Result<Value> {
    let text = checked(response)?
        .body_mut()
        .read_to_string()
        .map_err(|_| anyhow!("Could not read the Meshy response"))?;
    serde_json::from_str(&text).map_err(|_| anyhow!("Meshy returned invalid JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    const KEY: &str = "mock-meshy-key";

    struct Request {
        line: String,
        headers: String,
        body: Vec<u8>,
    }

    fn mock(
        replies: impl FnOnce(&str) -> Vec<(u16, Vec<u8>)>,
    ) -> (String, JoinHandle<Vec<Request>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let replies = replies(&base);
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            replies
                .into_iter()
                .map(|(status, response)| {
                    let stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    && Instant::now() < deadline =>
                            {
                                thread::sleep(Duration::from_millis(1));
                            }
                            Err(e) => panic!("waiting for mock request: {e}"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let mut headers = String::new();
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header == "\r\n" || header.is_empty() {
                            break;
                        }
                        headers.push_str(&header.to_ascii_lowercase());
                    }
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map_or(0, |length| length.trim().parse().unwrap());
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let stream = reader.get_mut();
                    write!(
                        stream,
                        "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        response.len()
                    )
                    .unwrap();
                    stream.write_all(&response).unwrap();
                    Request {
                        line,
                        headers,
                        body,
                    }
                })
                .collect()
        });
        (base, server)
    }

    fn local_agent() -> ureq::Agent {
        super::super::build_agent_with_https(0, false)
    }

    fn client<'a>(base: &'a str, cache: PathBuf, agent: &'a ureq::Agent) -> Client<'a> {
        Client {
            base,
            key: KEY,
            auth: agent,
            download: agent,
            cache,
            interval: Duration::ZERO,
            timeout: Duration::from_secs(3),
        }
    }

    fn text() -> Input {
        Input::Text {
            prompt: "a simple wooden chair".into(),
            negative_prompt: Some("metal".into()),
        }
    }

    fn glb() -> Vec<u8> {
        let json = br#"{"asset":{"version":"2.0"}} "#;
        let mut glb = b"glTF".to_vec();
        for word in [2, 20 + json.len() as u32, json.len() as u32, 0x4E4F_534A] {
            glb.extend(word.to_le_bytes());
        }
        glb.extend(json);
        glb
    }

    #[test]
    fn text_preview_polls_downloads_and_reuses_cached_glb() {
        let (base, server) = mock(|base| {
            let done =
                json!({"status":"SUCCEEDED","model_urls":{"glb":format!("{base}/model.glb")}})
                    .to_string()
                    .into_bytes();
            vec![
                (202, br#"{"result":"text-task"}"#.to_vec()),
                (200, br#"{"status":"IN_PROGRESS"}"#.to_vec()),
                (200, done.clone()),
                (200, glb()),
                (202, br#"{"result":"text-task"}"#.to_vec()),
                (200, done),
            ]
        });
        let cache = super::super::unique(&std::env::temp_dir().join("meshy-test"), "cache");
        let agent = local_agent();
        let client = client(&base, cache.clone(), &agent);
        let model = client.generate(text()).unwrap();
        assert_eq!(model.id, "text-task");
        assert_eq!(model.path, cache.join("text-task.glb"));
        assert_eq!(std::fs::read(&model.path).unwrap(), glb());
        assert_eq!(client.generate(text()).unwrap().path, model.path);
        std::fs::remove_dir_all(cache).unwrap();

        let requests = server.join().unwrap();
        assert!(requests[0].line.starts_with("POST /openapi/v2/text-to-3d "));
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[0].body).unwrap(),
            json!({"mode":"preview","prompt":"a simple wooden chair","ai_model":"latest","negative_prompt":"metal"})
        );
        for request in [&requests[1], &requests[2]] {
            assert!(
                request
                    .line
                    .starts_with("GET /openapi/v2/text-to-3d/text-task ")
            );
        }
        assert!(requests[3].line.starts_with("GET /model.glb "));
        for request in &requests {
            assert!(request.headers.contains("user-agent: rust-blender-mcp/"));
        }
        assert!(
            requests[0]
                .headers
                .contains("authorization: bearer mock-meshy-key")
        );
        assert!(
            requests[1]
                .headers
                .contains("authorization: bearer mock-meshy-key")
        );
        assert!(!requests[3].headers.contains("authorization:"));
    }

    #[test]
    fn image_submits_documented_models_and_accepts_unified_task_output() {
        let (base, server) = mock(|base| {
            vec![
            (202, br#"{"id":"image-task"}"#.to_vec()),
            (404, vec![]),
            (200, json!({"status":"SUCCEEDED","output":{"model_urls":{"glb":format!("{base}/model.glb")}}}).to_string().into_bytes()),
            (200, glb()),
        ]
        });
        let agent = local_agent();
        let cache = super::super::unique(&std::env::temp_dir().join("meshy-test"), "cache");
        let model = client(&base, cache.clone(), &agent)
            .generate(Input::Image {
                image_url: "https://example.com/chair.png".into(),
                should_texture: true,
            })
            .unwrap();
        assert_eq!(std::fs::read(model.path).unwrap(), glb());
        std::fs::remove_dir_all(cache).unwrap();
        let requests = server.join().unwrap();
        assert!(
            requests[0]
                .line
                .starts_with("POST /openapi/v2/image-to-3d ")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[0].body).unwrap(),
            json!({"image_url":"https://example.com/chair.png","ai_model":"latest","should_texture":true,"texture_model":"meshy-7"})
        );
        assert!(
            requests[1]
                .line
                .starts_with("GET /openapi/v2/image-to-3d/image-task ")
        );
        assert!(
            requests[2]
                .line
                .starts_with("GET /openapi/v2/tasks/image-task ")
        );
    }

    #[test]
    fn errors_do_not_include_remote_bodies_or_the_key() {
        let agent = local_agent();
        for (replies, expected) in [
            (vec![(401, KEY.as_bytes().to_vec())], "invalid API key"),
            (vec![(402, vec![])], "not enough Meshy credits"),
            (vec![(403, vec![])], "access denied"),
            (vec![(429, vec![])], "rate limit exceeded"),
            (
                vec![
                    (202, br#"{"result":"task-id"}"#.to_vec()),
                    (
                        200,
                        br#"{"status":"FAILED","task_error":{"message":"mock-meshy-key"}}"#
                            .to_vec(),
                    ),
                ],
                "task task-id failed",
            ),
            (
                vec![
                    (202, br#"{"result":"task-id"}"#.to_vec()),
                    (200, br#"{"status":"CANCELED"}"#.to_vec()),
                ],
                "task task-id was canceled",
            ),
            (
                vec![
                    (202, br#"{"result":"task-id"}"#.to_vec()),
                    (200, br#"{"status":"SUCCEEDED"}"#.to_vec()),
                ],
                "returned no GLB",
            ),
        ] {
            let (base, server) = mock(|_| replies);
            let cache = super::super::unique(&std::env::temp_dir().join("meshy-test"), "cache");
            let result = client(&base, cache, &agent).generate(text());
            let error = format!("{:#}", result.err().unwrap());
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains(KEY), "{error}");
            server.join().unwrap();
        }
    }

    #[test]
    #[ignore = "uses Meshy credits and requires MESHY_API_KEY"]
    fn live_smoke_text_to_3d() {
        let key = std::env::var("MESHY_API_KEY").expect("set MESHY_API_KEY");
        let client = Client::new(&key);
        let balance = || {
            read_json(client.get("/openapi/v1/balance", Duration::from_secs(30))).unwrap()
                ["balance"].as_i64().expect("Meshy balance")
        };
        let before = balance();
        println!("Balance before: {before}");
        assert!(
            before >= 20,
            "not enough credits for the 20-credit generation"
        );
        let result = generate(
            &key,
            Input::Text {
                prompt: "a simple wooden chair".into(),
                negative_prompt: None,
            },
        );
        let after = balance();
        println!("Balance after: {after}");
        println!("Credits used: {}", before - after);
        let model = result.unwrap();
        let mut file = std::fs::File::open(&model.path).unwrap();
        let mut magic = [0; 4];
        file.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, b"glTF");
        println!(
            "Task ID: {}\nStatus: SUCCEEDED\nGLB byte size: {}",
            model.id,
            file.metadata().unwrap().len()
        );
        assert!((0..50).contains(&(before - after)));
    }
}
