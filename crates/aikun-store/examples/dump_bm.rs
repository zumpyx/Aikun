//! 一次性调试工具:连上已配置的库,解密打印指定渠道的 zcode 业务 token。
//! 用法:AIKUN_DATABASE_URL=postgres://user:pass@host:5432/aikun \
//!   cargo run -p aikun-store --example dump_bm -- <provider_id>
fn main() {
    let url = std::env::var("AIKUN_DATABASE_URL").expect("设置 AIKUN_DATABASE_URL");
    let pid = std::env::args().nth(1).expect("provider id 参数");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let schema = std::env::var("AIKUN_DB_SCHEMA")
            .unwrap_or_else(|_| aikun_store::postgres::DEFAULT_SCHEMA.to_string());
        let pool = aikun_store::postgres::PgPool::connect(&url, &schema, 1)
            .await
            .unwrap();
        let cipher = aikun_store::crypto::KeyCipher::from_secret(
            &std::env::var("AIKUN_ENCRYPTION_KEY").expect("AIKUN_ENCRYPTION_KEY"),
        );
        let store =
            aikun_store::postgres::channels_store::PgChannels::new(pool.clone(), cipher.clone());
        use aikun_store::postgres::channels_store::ChannelStore as _;
        let Some(row) = store.find_zcode_oauth(&pid).await.unwrap() else {
            println!("NOT_FOUND");
            return;
        };
        let enc = row.business_token;
        if enc.is_empty() {
            println!("EMPTY");
        } else {
            match cipher.decrypt(&enc) {
                Some(plain) => println!("BM={plain}"),
                None => println!("DECRYPT_FAIL len={}", enc.len()),
            }
        }
        pool.close();
    });
}
