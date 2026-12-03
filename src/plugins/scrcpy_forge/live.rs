//! One bounded latest-frame stream per visible device. Never queue frames.
use super::{preview, service::Client};
use futures_util::{SinkExt, StreamExt};
use gtk::prelude::*;
use std::{
    cell::Cell,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
    time::Duration,
};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Target {
    pub key: String,
    pub generation: String,
    pub picture: gtk::Picture,
    pub status: gtk::Label,
    pub hash: Rc<Cell<Option<u64>>>,
    pub size: preview::Size,
}
struct Entry {
    token: CancellationToken,
    generation: String,
    size: preview::Size,
}
#[derive(Default)]
pub(super) struct Streams {
    active: HashMap<String, Entry>,
}
impl Streams {
    pub fn stop(&mut self) {
        for (_, entry) in self.active.drain() {
            entry.token.cancel();
        }
    }
    pub fn sync(
        &mut self,
        desired: Vec<Target>,
        client: &Client,
        handle: &tokio::runtime::Handle,
        cancellation: &CancellationToken,
    ) {
        self.active.retain(|key, entry| {
            let keep = desired
                .iter()
                .any(|t| &t.key == key && t.generation == entry.generation && t.size == entry.size);
            if !keep {
                entry.token.cancel();
            }
            keep
        });
        for target in desired {
            if self.active.contains_key(&target.key) {
                continue;
            }
            let token = cancellation.child_token();
            self.active.insert(
                target.key.clone(),
                Entry {
                    token: token.clone(),
                    generation: target.generation.clone(),
                    size: target.size,
                },
            );
            start(target, client.clone(), handle.clone(), token);
        }
    }
}
impl Drop for Streams {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
enum Frame {
    Waiting,
    Image(bytes::Bytes),
    Disconnected,
}
fn start(
    target: Target,
    client: Client,
    handle: tokio::runtime::Handle,
    cancellation: CancellationToken,
) {
    let (tx, mut rx) = tokio::sync::watch::channel(Frame::Waiting);
    let token = cancellation.clone();
    let key = target.key.clone();
    handle.spawn(async move {
        let config=WebSocketConfig::default().max_message_size(Some(8*1024*1024)).max_frame_size(Some(8*1024*1024));
        let mut failures=0_u32;
        loop {
            let Ok(request)=client.preview_stream_request(&key) else {tx.send_replace(Frame::Disconnected);return;};
            let result=tokio::select!{_ = token.cancelled()=>return,result=tokio::time::timeout(Duration::from_secs(4),tokio_tungstenite::connect_async_with_config(request,Some(config),true))=>result};
            if let Ok(Ok((mut socket,_)))=result {
                loop {
                    let message=tokio::select!{_ = token.cancelled()=>return,result=tokio::time::timeout(Duration::from_secs(15),socket.next())=>match result {Ok(message)=>message,Err(_)=>break}};
                    match message {
                        Some(Ok(Message::Binary(bytes)))=>{if failures>0 {crate::core::error_limiter::recovered(&format!("scrcpy-forge:stream:{key}"));}failures=0;tx.send_replace(Frame::Image(bytes));},
                        Some(Ok(Message::Ping(bytes)))=>{let sent=tokio::select!{_=token.cancelled()=>return,result=tokio::time::timeout(Duration::from_secs(2),socket.send(Message::Pong(bytes)))=>result};if !matches!(sent,Ok(Ok(()))){break;}},
                        Some(Ok(Message::Close(_)))|Some(Err(_))|None=>break,
                        _=>{}
                    }
                }
            }
            tx.send_replace(Frame::Disconnected);
            failures=failures.saturating_add(1);
            crate::core::error_limiter::warn(format!("scrcpy-forge:stream:{key}"),"实时预览连接中断，正在重试");
            tokio::select!{_=token.cancelled()=>return,_=tokio::time::sleep(Duration::from_secs((1u64<<failures.min(5)).min(30)))=>{}}
        }
    });
    let picture = target.picture.downgrade();
    let status = target.status.downgrade();
    let hash = target.hash;
    let size = target.size;
    let worker_handle = handle.clone();
    glib::MainContext::default().spawn_local(async move {
        // The backend profile still governs capture; the card never needs
        // more than 20 decoded projections per second. Reduced mode closes
        // this stream altogether and uses sparse HTTP snapshots.
        let mut next=std::time::Instant::now();
        loop {
            tokio::select!{_=cancellation.cancelled()=>break,result=rx.changed()=>if result.is_err(){break;}}
            let delay=next.saturating_duration_since(std::time::Instant::now());
            if !delay.is_zero(){tokio::select!{_=cancellation.cancelled()=>break,_=glib::timeout_future(delay)=>{}}}
            // Read the newest frame after waiting, rather than decoding a
            // frame that was superseded while waiting for the rate limit.
            let frame=rx.borrow_and_update().clone();
            match frame {
                Frame::Waiting=>{},
                Frame::Disconnected=>{if let Some(status)=status.upgrade(){status.set_text("实时预览重连中");}},
                Frame::Image(bytes)=> {
                    let old_hash=hash.get();let token=cancellation.clone();
                    let task=worker_handle.spawn(async move {
                        let mut h=DefaultHasher::new();bytes.hash(&mut h);let value=h.finish();
                        if old_hash==Some(value){return Ok::<_,anyhow::Error>((value,None));}
                        let tex=preview::decode(bytes,size,token).await?;Ok((value,Some(tex)))
                    });
                    let result=tokio::select!{_=cancellation.cancelled()=>break,result=task=>result};
                    if cancellation.is_cancelled(){break;}
                    if let Ok(Ok((value,texture)))=result {
                        let Some(picture)=picture.upgrade() else {break;};
                        if picture.is_mapped(){if let Some(texture)=texture{picture.set_paintable(Some(&texture));}hash.set(Some(value));if let Some(status)=status.upgrade(){status.set_text("");}}
                    }
                    next=std::time::Instant::now()+Duration::from_millis(50);
                }
            }
        }
    });
}
