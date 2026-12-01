use rust_operator::WebpageSpec;

fn main() -> anyhow::Result<()> {
    let wp = rust_operator::Webpage::new(
        "example",
        WebpageSpec {
            html: Some("<!doctype html></html>".to_string()),
            html_from: None,
            replicas: 1,
        },
    );

    println!("{}", serde_json::to_string_pretty(&wp)?);

    Ok(())
}
