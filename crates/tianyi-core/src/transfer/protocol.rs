//! 上传服务端点与分片 PUT 的请求、解析。

use crate::client::TianyiClient;
use crate::crypto;
use crate::error::{Error, Result};
use crate::models::{CommitFile, InitMultiUploadResp, UploadUrlsData};

/// 初始化多分片上传
pub async fn init_multipart_upload(
    client: &TianyiClient,
    parent_folder_id: &str,
    file_name: &str,
    file_size: u64,
    file_md5: &str,
    slice_md5s: &[String],
    slice_size: i64,
) -> Result<InitMultiUploadResp> {
    let is_family = client.is_family();
    let mut params = std::collections::HashMap::new();
    params.insert("parentFolderId".to_string(), parent_folder_id.to_string());
    params.insert("fileName".to_string(), urlencoding(file_name));
    params.insert("fileSize".to_string(), file_size.to_string());
    params.insert("sliceSize".to_string(), slice_size.to_string());
    let slice_md5 = if slice_md5s.len() > 1 {
        crypto::md5_of_joined(&slice_md5s.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    } else {
        file_md5.to_string()
    };
    params.insert("fileMd5".to_string(), file_md5.to_string());
    params.insert("sliceMd5".to_string(), slice_md5);
    if is_family {
        params.insert("familyId".to_string(), client.family_id());
    }

    let url = if is_family {
        format!("{}/family/initMultiUpload", client.upload_base_url())
    } else {
        format!("{}/person/initMultiUpload", client.upload_base_url())
    };

    let text = client.get_json_encrypted(&url, params, is_family).await?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse init: {e}")))?;
    let data = &v["data"];
    let upload_file_id = data["uploadFileId"].as_str().unwrap_or("").to_string();
    if upload_file_id.is_empty() {
        return Err(Error::Api(format!(
            "initMultiUpload: no uploadFileId in resp: {}",
            text.chars().take(300).collect::<String>()
        )));
    }
    Ok(InitMultiUploadResp {
        upload_type: data["uploadType"].as_i64().unwrap_or(0) as i32,
        upload_host: data["uploadHost"].as_str().unwrap_or("").to_string(),
        upload_file_id,
        file_data_exists: data["fileDataExists"].as_i64().unwrap_or(0) as i32,
    })
}

/// 获取分片上传 URL
pub async fn get_multi_upload_urls(
    client: &TianyiClient,
    upload_file_id: &str,
    part_infos: &[String],
) -> Result<Vec<(i32, UploadUrlsData)>> {
    let is_family = client.is_family();
    let mut params = std::collections::HashMap::new();
    params.insert("uploadFileId".to_string(), upload_file_id.to_string());
    params.insert("partInfo".to_string(), part_infos.join(","));

    let url = if is_family {
        format!("{}/family/getMultiUploadUrls", client.upload_base_url())
    } else {
        format!("{}/person/getMultiUploadUrls", client.upload_base_url())
    };

    let text = client.get_json_encrypted(&url, params, is_family).await?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse urls: {e}")))?;

    let upload_urls = v["uploadUrls"].as_object().ok_or_else(|| {
        Error::Api(format!(
            "getMultiUploadUrls: no uploadUrls in resp: {}",
            text.chars().take(300).collect::<String>()
        ))
    })?;

    let mut list = Vec::new();
    for (k, item) in upload_urls {
        if let Some(part_num) = k.strip_prefix("partNumber_") {
            if let Ok(num) = part_num.parse::<i32>() {
                list.push((
                    num,
                    UploadUrlsData {
                        request_url: item["requestURL"].as_str().unwrap_or("").to_string(),
                        request_header: item["requestHeader"].as_str().unwrap_or("").to_string(),
                    },
                ));
            }
        }
    }
    list.sort_by_key(|(n, _)| *n);
    if list.is_empty() {
        return Err(Error::Api(format!(
            "getMultiUploadUrls: no usable partNumber entries, resp: {}",
            text.chars().take(300).collect::<String>()
        )));
    }
    Ok(list)
}

/// 解析 requestHeader（& 分隔的 k=v）
pub fn parse_http_headers(header_str: &str) -> Vec<(String, String)> {
    header_str
        .split('&')
        .filter_map(|part| {
            let mut it = part.splitn(2, '=');
            let k = it.next()?.trim().to_string();
            let v = it.next().unwrap_or("").trim().to_string();
            if k.is_empty() {
                None
            } else {
                Some((k, v))
            }
        })
        .collect()
}

/// PUT 分片数据
pub async fn put_part(
    client: &TianyiClient,
    url: &str,
    headers: &[(String, String)],
    data: &[u8],
) -> Result<()> {
    put_part_bytes(client, url, headers, bytes::Bytes::copy_from_slice(data)).await
}

pub(super) async fn put_part_bytes(
    client: &TianyiClient,
    url: &str,
    headers: &[(String, String)],
    data: bytes::Bytes,
) -> Result<()> {
    let mut req = client
        .upload_client()
        .put(url)
        .body(data)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        // 与 OpenList 189pc put 一致：追加 clientSuffix 查询参数
        .query(&crate::crypto::client_suffix());
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await?;
    let status = resp.status();
    let body = resp.bytes().await?;
    if !status.is_success() {
        return Err(Error::Api(format!(
            "put part http {status}: {}",
            String::from_utf8_lossy(&body)
                .chars()
                .take(200)
                .collect::<String>()
        )));
    }
    Ok(())
}

/// 提交上传
pub async fn commit_multipart_upload(
    client: &TianyiClient,
    upload_file_id: &str,
    overwrite: bool,
) -> Result<CommitFile> {
    let is_family = client.is_family();
    let mut params = std::collections::HashMap::new();
    params.insert("uploadFileId".to_string(), upload_file_id.to_string());
    params.insert("isLog".to_string(), "0".to_string());
    params.insert(
        "opertype".to_string(),
        if overwrite {
            "3".to_string()
        } else {
            "1".to_string()
        },
    );

    let url = if is_family {
        format!("{}/family/commitMultiUploadFile", client.upload_base_url())
    } else {
        format!("{}/person/commitMultiUploadFile", client.upload_base_url())
    };

    let text = client.get_json_encrypted(&url, params, is_family).await?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse commit: {e}")))?;
    let f = &v["file"];
    if f["userFileId"].as_str().unwrap_or("").is_empty() {
        return Err(Error::Api(format!(
            "commitMultiUploadFile: no file in resp: {}",
            text.chars().take(300).collect::<String>()
        )));
    }
    Ok(CommitFile {
        user_file_id: f["userFileId"].as_str().unwrap_or("").to_string(),
        file_name: f["fileName"].as_str().unwrap_or("").to_string(),
        file_size: f["fileSize"].as_i64().unwrap_or(0),
        file_md5: f["fileMd5"].as_str().unwrap_or("").to_string(),
        create_date: f["createDate"].as_str().unwrap_or("").to_string(),
    })
}

fn urlencoding(s: &str) -> String {
    // 天翼云盘需要 url.QueryEscape，Rust 的 percent-encoding 结果不同。
    // 使用自定义实现近似 Go 的 QueryEscape
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}
