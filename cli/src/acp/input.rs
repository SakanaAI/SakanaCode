//! Stage client bytes privately, then let core inspect and keep the attachments.
use std::io::{Read, Write};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::Url;
use sakanacode_core::{attachments, policy::Policy, protocol::Attachment};
use serde::Deserialize;

use super::{invalid, RpcResult};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Block {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime: String,
    },
    Resource {
        resource: Resource,
    },
    ResourceLink {
        uri: String,
        name: String,
    },
}

#[derive(Deserialize)]
pub(super) struct Resource {
    uri: String,
    text: Option<String>,
    blob: Option<String>,
}

fn decode(data: &str) -> RpcResult<Vec<u8>> {
    STANDARD.decode(data).map_err(|_| invalid("Invalid base64"))
}

pub(super) fn prepare(
    blocks: Vec<Block>,
    cwd: &Path,
    id: &str,
    policy: &Policy,
) -> RpcResult<(String, Vec<Attachment>)> {
    let mut text = Vec::new();
    let mut files = Vec::new();
    let mut staged = Vec::new();
    let mut budget = 32 * 1024 * 1024;
    for block in blocks {
        let (bytes, name, image) = match block {
            Block::Text { text: part } => {
                text.push(part);
                continue;
            }
            Block::Image { data, mime } if mime.starts_with("image/") => {
                (decode(&data)?, "image".to_owned(), true)
            }
            Block::Resource {
                resource:
                    Resource {
                        uri,
                        text: Some(body),
                        blob: None,
                    },
            } => {
                text.push(format!("{uri}\n{body}"));
                continue;
            }
            Block::Resource {
                resource:
                    Resource {
                        uri,
                        blob: Some(data),
                        text: None,
                    },
            } => (
                decode(&data)?,
                uri.rsplit('/').next().unwrap_or("resource").to_owned(),
                false,
            ),
            Block::ResourceLink { uri, name } => {
                let url = Url::parse(&uri).map_err(|_| invalid("Invalid resource URI"))?;
                if url.scheme() != "file" {
                    text.push(format!("{name}: {uri}"));
                    continue;
                }
                let path = url
                    .to_file_path()
                    .map_err(|_| invalid("Expected a local file URI"))?;
                let mut data = Vec::new();
                policy
                    .open_confined_read(&path)
                    .map_err(|_| invalid("Resource unavailable under current policy"))?
                    .take(budget + 1)
                    .read_to_end(&mut data)?;
                (data, name, false)
            }
            _ => return Err(invalid("Expected an image or exactly one of text and blob")),
        };
        budget = budget
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| invalid("Attachments exceed 32 MiB"))?;
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(&bytes)?;
        let mut attachment = attachments::inspect(file.path())?;
        if image && !attachment.is_image() {
            return Err(invalid("Invalid image content"));
        }
        attachment.name = name;
        files.push(attachment);
        staged.push(file);
    }
    let text = text.join("\n");
    if text.trim().is_empty() && files.is_empty() {
        return Err(invalid("Empty prompt"));
    }
    Ok((text, attachments::keep(cwd, id, files)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_resources_respect_policy_and_survive_staging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note");
        std::fs::write(&path, "example").unwrap();
        let blocks = || {
            vec![Block::ResourceLink {
                uri: Url::from_file_path(&path).unwrap().to_string(),
                name: "note".into(),
            }]
        };
        assert!(prepare(blocks(), dir.path(), "session", &Policy::strict()).is_err());
        let (_, files) = prepare(
            blocks(),
            dir.path(),
            "session",
            &Policy::read_only([dir.path().to_path_buf()]),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(attachments::resolve(dir.path(), "session", &files[0]).unwrap()).unwrap(),
            b"example"
        );
    }
}
