use crate::reqwest::ReqwestClient;
use anyhow::{Context, Result};
use async_trait::async_trait;
use rss::Channel;
use std::time::Duration;

pub trait UseReqwest {
    fn reqwest_client(&self) -> &ReqwestClient;
}

#[async_trait]
pub trait RssClient: UseReqwest {
    // async fn create_list(&self, url: &str) -> Result<Channel> {
    //     let channel = self.request_feed(url).await?;
    //     println!("rss channel info: {:?}", channel);
    //     for item in channel.items() {
    //         println!("channel item: {:?}", item)
    //     }
    //     Ok(channel)
    // }

    async fn request_feed(&self, url: &str) -> Result<Channel> {
        let content = self
            .reqwest_client()
            .client()
            .get(url)
            .send()
            .await
            .context(format!("In reqwest url: {url}"))?
            .bytes()
            .await?;
        let channel =
            Channel::read_from(&content[..]).context(format!("In read rss url: {url}"))?;
        Ok(channel)
    }
}

pub trait UseRssClient {
    type CLIENT: RssClient + Send + Sync;
    fn rss_client(&self) -> &Self::CLIENT;
}

pub struct RssClientImpl {
    reqwest_client: ReqwestClient,
}

impl RssClientImpl {
    pub fn new(
        user_agent: impl Into<String>,
        timeout: Duration,
        connect_timeout: Duration,
    ) -> Self {
        // TODO: Make client construction configurable by callers.
        let client = ReqwestClient::new(
            Some(user_agent.into().as_str()),
            Some(timeout),
            Some(connect_timeout),
            Some(2),
        )
        .unwrap();
        Self {
            reqwest_client: client,
        }
    }
}

impl UseReqwest for RssClientImpl {
    fn reqwest_client(&self) -> &ReqwestClient {
        &self.reqwest_client
    }
}

impl RssClient for RssClientImpl {}

#[cfg(test)]
mod tests {
    use rss::Channel;

    #[test]
    fn parses_minimal_rss_feed() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Example Feed</title>
    <link>https://example.com/</link>
    <description>Example description</description>
    <item>
      <title>First item</title>
      <link>https://example.com/first</link>
      <description>Item description</description>
    </item>
  </channel>
</rss>"#;

        let channel = Channel::read_from(&xml[..]).unwrap();

        assert_eq!(channel.title(), "Example Feed");
        assert_eq!(channel.items().len(), 1);
        assert_eq!(channel.items()[0].title(), Some("First item"));
    }

    #[test]
    fn rejects_malformed_rss_feed() {
        let xml = br#"<rss version="2.0"><channel><title>broken</channel></rss>"#;

        assert!(Channel::read_from(&xml[..]).is_err());
    }
}
