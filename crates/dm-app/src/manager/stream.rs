//! Video and sound streams (HLS `.m3u8` playlists): fetched segment by segment over the
//! networks, like any download, and joined into one file by `dm_core::hls`.

use super::*;

/// A stream download's choice of quality.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Stream {
    /// An index into the master playlist's qualities; None: the highest bandwidth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<usize>,
    /// The language of its sound track (None: the stream's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
}

impl Manager {
    /// What a stream's playlist offers (its qualities, length), and whether dm can
    /// download it at all, asked over the network used for lookups. A link caught in the
    /// browser sends the browser's headers.
    pub async fn inspect_stream(&self, url: &str, browser: Option<u64>) -> Result<(String, dm_core::stream::StreamInfo), String> {
        let url = url.trim();
        dm_core::naming::file_name_from_url(url).ok_or("The address must start with http:// or https://")?;
        let (link, opts) = {
            let mut g = self.lock();
            let link = self.lookup_link(&mut g).ok_or("No network is turned on and connected")?;
            let opts = Options {
                headers: self.caught_headers(&g, browser, url),
                budgets: g.caps.iter().map(|(n, c)| (n.clone(), c.budget.clone())).collect(),
                ..self.base.clone()
            };
            (link, opts)
        };
        let info = dm_core::stream::inspect(url, std::slice::from_ref(&link), opts).await.map_err(|e| e.to_string())?;
        Ok((link.name, info))
    }
}
