//! SurrealDB 源库的只读导出:走 HTTP 的 `/signin` 与 `/sql`(JSON)。
//! 只发登录和 `SELECT`,绝不写源库。

use serde_json::{Value, json};

/// 解析后的源库地址。
pub struct SourceUrl {
    /// HTTP 入口(`ws://` 换成 `http://`,`wss://` 换成 `https://`)。
    pub http_base: String,
    pub ns: String,
    pub db: String,
    pub user: String,
    pub pass: String,
}

impl SourceUrl {
    /// 给人看的描述,不带口令。
    pub fn describe(&self) -> String {
        format!(
            "{} (ns={} db={} user={})",
            self.http_base, self.ns, self.db, self.user
        )
    }
}

/// 解析 `ws://主机:8000?ns=&db=&user=&pass=`(也接受 http / https)。
pub fn parse_url(raw: &str) -> Result<SourceUrl, String> {
    let raw = raw.trim();
    let (base, query) = raw.split_once('?').unwrap_or((raw, ""));
    let lower = base.to_ascii_lowercase();
    let rest = ["wss://", "ws://", "https://", "http://"]
        .iter()
        .find_map(|scheme| lower.strip_prefix(scheme))
        .ok_or_else(|| {
            format!("SurrealDB 地址非法(应为 ws://主机:8000?ns=&db=&user=&pass=):{base:?}")
        })?;
    if rest.is_empty() {
        return Err("SurrealDB 地址缺少主机".to_string());
    }
    let http_base = if lower.starts_with("ws") {
        format!(
            "http{s}://{rest}",
            s = if lower.starts_with("wss") { "s" } else { "" }
        )
    } else {
        lower
    };
    let mut ns = "aikun".to_string();
    let mut db = "aikun".to_string();
    let mut user = None;
    let mut pass = None;
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("SurrealDB 地址的 query 参数非法(应为 k=v):{pair:?}"))?;
        match key {
            "ns" => ns = value.to_string(),
            "db" => db = value.to_string(),
            "user" => user = Some(value.to_string()),
            "pass" => pass = Some(value.to_string()),
            other => {
                return Err(format!(
                    "SurrealDB 地址不支持 query 参数 {other:?}(可用:ns/db/user/pass)"
                ));
            }
        }
    }
    Ok(SourceUrl {
        http_base,
        ns,
        db,
        user: user.ok_or("SurrealDB 地址缺少 user")?,
        pass: pass.ok_or("SurrealDB 地址缺少 pass")?,
    })
}

/// 已登录的源库连接。
pub struct Source {
    url: SourceUrl,
    http: reqwest::Client,
    token: String,
}

impl Source {
    /// 建连并登录。
    pub async fn connect(url: SourceUrl) -> Result<Source, String> {
        // 数据库端点直连:不读环境里的代理设置
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;
        let mut source = Source {
            url,
            http,
            token: String::new(),
        };
        source.signin().await?;
        Ok(source)
    }

    pub fn describe(&self) -> String {
        self.url.describe()
    }

    /// 登录:账号可能定义在 root、命名空间、数据库任意一级,认证失败就
    /// 换下一级(与网关连接时的做法一致);网络错误不重试。
    async fn signin(&mut self) -> Result<(), String> {
        let attempts = [
            json!({ "user": self.url.user, "pass": self.url.pass }),
            json!({ "ns": self.url.ns, "user": self.url.user, "pass": self.url.pass }),
            json!({
                "ns": self.url.ns, "db": self.url.db,
                "user": self.url.user, "pass": self.url.pass,
            }),
        ];
        for body in attempts {
            let response = self
                .http
                .post(format!("{}/signin", self.url.http_base))
                .json(&body)
                .send()
                .await
                .map_err(|e| format!("连接 SurrealDB 登录接口失败: {e}"))?;
            match response.status().as_u16() {
                200 => {
                    let body: Value = response
                        .json()
                        .await
                        .map_err(|e| format!("读取登录响应失败: {e}"))?;
                    let token = body["token"]
                        .as_str()
                        .filter(|t| !t.is_empty())
                        .ok_or_else(|| format!("登录响应里没有 token: {body}"))?;
                    self.token = token.to_string();
                    return Ok(());
                }
                // 换下一级再试
                401 => {}
                status => return Err(format!("SurrealDB 登录返回 HTTP {status}")),
            }
        }
        Err(format!(
            "SurrealDB 登录失败:账号或口令不对(root / 命名空间 / 数据库三级都试过;命名空间 {},数据库 {})",
            self.url.ns, self.url.db
        ))
    }

    /// 执行一条只读查询,返回结果行。令牌过期(401)时重新登录重试一次。
    pub async fn select(&mut self, sql: &str) -> Result<Vec<Value>, String> {
        for attempt in 0..2 {
            let response = self
                .http
                .post(format!("{}/sql", self.url.http_base))
                .bearer_auth(&self.token)
                .header("Surreal-NS", &self.url.ns)
                .header("Surreal-DB", &self.url.db)
                .header("Accept", "application/json")
                .body(format!("{sql};"))
                .send()
                .await
                .map_err(|e| format!("查询 SurrealDB 失败: {e}"))?;
            match response.status().as_u16() {
                200 => {
                    let body: Vec<Value> = response
                        .json()
                        .await
                        .map_err(|e| format!("读取查询响应失败: {e}"))?;
                    return parse_rows(body, sql);
                }
                401 if attempt == 0 => self.signin().await?,
                status => return Err(format!("查询 SurrealDB 返回 HTTP {status}")),
            }
        }
        Err("查询 SurrealDB 失败:登录后仍被拒绝".to_string())
    }
}

fn parse_rows(body: Vec<Value>, sql: &str) -> Result<Vec<Value>, String> {
    let outcome = body
        .into_iter()
        .next()
        .ok_or_else(|| format!("查询 {sql:?} 返回了空响应"))?;
    if outcome["status"] != "OK" {
        return Err(format!("查询 {sql:?} 被拒绝: {}", outcome["detail"]));
    }
    let Value::Array(rows) = &outcome["result"] else {
        return Err(format!(
            "查询 {sql:?} 的结果不是行集合: {}",
            outcome["result"]
        ));
    };
    Ok(rows.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_url_accepts_ws_and_http_and_keeps_the_password_out_of_its_description() {
        let url =
            parse_url("ws://192.168.252.2:8000?ns=aikun&db=aikun&user=aikun&pass=s3cret").unwrap();
        assert_eq!(url.http_base, "http://192.168.252.2:8000");
        assert_eq!(
            (url.ns.as_str(), url.db.as_str(), url.user.as_str()),
            ("aikun", "aikun", "aikun")
        );
        assert!(!url.describe().contains("s3cret"));

        assert_eq!(
            parse_url("wss://db.example.com?ns=p&user=root&pass=x")
                .unwrap()
                .http_base,
            "https://db.example.com"
        );
        assert_eq!(
            parse_url("http://127.0.0.1:8000?user=root&pass=x")
                .unwrap()
                .http_base,
            "http://127.0.0.1:8000"
        );
        assert!(
            parse_url("postgres://h/db?user=a&pass=b").is_err(),
            "目标库地址不是源库地址"
        );
        assert!(
            parse_url("ws://h:8000?user=root").is_err(),
            "只给 user 不给 pass"
        );
        assert!(
            parse_url("ws://h:8000?user=root&pass=x&shard=1").is_err(),
            "未知参数"
        );
    }

    #[test]
    fn rows_come_out_of_the_statement_envelope() {
        let body = vec![json!({"result": [{"id": {"user": "u1"}}], "status": "OK", "time": "1ms"})];
        assert_eq!(parse_rows(body, "SELECT 1").unwrap()[0]["id"]["user"], "u1");
        let denied = vec![json!({"status": "Err", "detail": "IAM denied"})];
        assert!(
            parse_rows(denied, "SELECT 1")
                .unwrap_err()
                .contains("IAM denied")
        );
    }
}
