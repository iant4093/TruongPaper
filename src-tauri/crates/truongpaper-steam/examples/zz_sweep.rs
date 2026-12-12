//! Local-only (not committed): like scene_sweep_download but with sort, tag and size limit.
//! zz_local_sweep <out> <count> <pages> <sort: subs|trend|new|top> <tag> <max_mb> [days]
use truongpaper_steam::browse::{WorkshopBrowseQuery, WorkshopSort};
use truongpaper_steam::guest_download::{
    download_guest_workshop, guest_availability, GuestAvailability,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let out = std::path::PathBuf::from(&a[1]);
    let want: usize = a[2].parse()?;
    let pages: u32 = a[3].parse()?;
    let sort = match a[4].as_str() {
        "trend" => WorkshopSort::Trending,
        "new" => WorkshopSort::Newest,
        "top" => WorkshopSort::TopRated,
        _ => WorkshopSort::MostSubscribed,
    };
    let tag = a[5].clone();
    let max_bytes: u64 = a[6].parse::<u64>()? * 1024 * 1024;
    let days: i32 = a.get(7).map_or(-1, |v| v.parse().unwrap());
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 TruongPaper-scene-sweep")
        .build()?;
    let mut done = 0;
    for page in 1..=pages {
        let browsed = truongpaper_steam::browse_workshop(
            &client,
            &WorkshopBrowseQuery {
                sort: sort.clone(),
                page,
                days,
                tags: vec![tag.clone()],
                ..Default::default()
            },
        )
        .await?;
        for chunk in browsed.items.chunks(30) {
            let ids: Vec<String> = chunk
                .iter()
                .map(|i| i.preview.workshop_id.clone())
                .collect();
            let avail = match guest_availability(&ids).await {
                Ok(v) => v,
                Err(e) => {
                    println!("avail failed: {e}");
                    continue;
                }
            };
            for item in chunk {
                let id = &item.preview.workshop_id;
                if done >= want || avail.get(id) != Some(&GuestAvailability::Available) {
                    continue;
                }
                if item.preview.file_size_bytes > max_bytes {
                    continue;
                }
                let dir = out.join(id);
                if dir.join("project.json").exists() {
                    continue;
                }
                println!(
                    "downloading {id} {:?} {}MB",
                    item.preview.title,
                    item.preview.file_size_bytes / 1048576
                );
                match tokio::time::timeout(
                    std::time::Duration::from_secs(600),
                    download_guest_workshop(id, &dir, |_| {}),
                )
                .await
                {
                    Ok(Ok(())) => {
                        done += 1;
                        if let Ok(resp) = client.get(&item.preview.preview_url).send().await {
                            if let Ok(b) = resp.bytes().await {
                                let _ = std::fs::write(dir.join("steam_preview.jpg"), b);
                            }
                        }
                        std::fs::write(dir.join("title.txt"), &item.preview.title)?;
                        std::fs::write(dir.join("sweep_tag.txt"), &tag)?;
                    }
                    Ok(Err(e)) => println!("  failed: {e}"),
                    Err(_) => println!("  timed out"),
                }
            }
        }
        if done >= want {
            break;
        }
    }
    println!("{done} ready ({tag})");
    Ok(())
}
