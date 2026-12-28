//! Chatwoot 风格官网实时在线客服小组件（Embeddable Website Live-Chat Widget）脚本生成器。
//!
//! 网站只需嵌入一行 `<script src="https://你的域名/api/widget/{widget_token}/embed.js" async></script>`，
//! 即可在右下角渲染零依赖、Shadow DOM 样式隔离的 Asp 实时客服气泡，与后台全渠道收件箱及 AI 知识库实时互通。

use crate::models::OmniInbox;

/// 生成可跨站嵌入的轻量级原生 JS 小组件代码（所有用户输入均通过 JSON 字符串安全转义防 XSS）。
pub fn render_web_widget_embed_js(inbox: &OmniInbox, api_origin: &str) -> String {
    let token = inbox.config.widget_token.trim();
    let accent = {
        let raw = inbox.config.widget_accent_color.trim();
        if raw.starts_with('#')
            && (raw.len() == 4 || raw.len() == 7)
            && raw[1..].bytes().all(|b| b.is_ascii_hexdigit())
        {
            raw
        } else {
            "#0d8a72"
        }
    };
    let title = if inbox.config.widget_title.trim().is_empty() {
        if inbox.name.trim().is_empty() {
            "Asp 在线客服"
        } else {
            inbox.name.trim()
        }
    } else {
        inbox.config.widget_title.trim()
    };
    let welcome = if inbox.config.widget_welcome_text.trim().is_empty() {
        "您好！有任何问题欢迎随时留言，我们与 AI 顾问将第一时间回复。"
    } else {
        inbox.config.widget_welcome_text.trim()
    };

    let cfg_json = serde_json::json!({
        "origin": api_origin.trim_end_matches('/'),
        "token": token,
        "accent": accent,
        "title": title,
        "welcome": welcome,
    })
    .to_string();

    format!(
        r#"(function(){{
  if(window.__ASP_WIDGET_LOADED__)return;
  window.__ASP_WIDGET_LOADED__=true;
  var CFG={cfg_json};
  var STORE_KEY='asp_widget_visitor_'+CFG.token;
  function getVisitorId(){{
    try{{
      var v=localStorage.getItem(STORE_KEY);
      if(v&&v.length>=8)return v;
      v='wv_'+Math.random().toString(36).slice(2,10)+Date.now().toString(36);
      localStorage.setItem(STORE_KEY,v);
      return v;
    }}catch(_){{return 'wv_'+Math.random().toString(36).slice(2,12);}}
  }}
  var visitorId=getVisitorId();
  var host=document.createElement('div');
  host.id='asp-live-widget-root';
  document.body.appendChild(host);
  var shadow=host.attachShadow?host.attachShadow({{mode:'open'}}):host;
  var style=document.createElement('style');
  style.textContent=
    ':host{{all:initial;font-family:-apple-system,BlinkMacSystemFont,"PingFang SC","Segoe UI",sans-serif}}'
    +'.fab{{position:fixed;right:20px;bottom:20px;z-index:2147483000;width:54px;height:54px;border-radius:16px;border:none;cursor:pointer;background:'+CFG.accent+';color:#fff;box-shadow:0 12px 32px rgba(0,0,0,.22);display:flex;align-items:center;justify-content:center;font-size:22px;transition:transform .18s ease}}'
    +'.fab:hover{{transform:translateY(-2px)}}'
    +'.box{{position:fixed;right:20px;bottom:86px;z-index:2147483000;width:356px;max-width:calc(100vw - 24px);height:510px;max-height:calc(100vh - 110px);background:#fff;border-radius:18px;box-shadow:0 24px 64px rgba(0,0,0,.22);border:1px solid rgba(22,22,20,.08);display:none;flex-direction:column;overflow:hidden}}'
    +'.box.open{{display:flex}}'
    +'.hd{{padding:14px 16px;background:'+CFG.accent+';color:#fff;display:flex;align-items:center;justify-content:space-between}}'
    +'.hd-t{{font-size:14.5px;font-weight:700;letter-spacing:-0.01em}}'
    +'.hd-s{{font-size:11.5px;opacity:.88;margin-top:2px}}'
    +'.cls{{background:rgba(255,255,255,.18);border:none;color:#fff;width:28px;height:28px;border-radius:8px;cursor:pointer;font-size:16px}}'
    +'.msgs{{flex:1;overflow-y:auto;padding:14px;background:#f5f3ee;display:flex;flex-direction:column;gap:8px}}'
    +'.row{{display:flex;flex-direction:column;max-width:84%}}'
    +'.row.in{{align-self:flex-end;align-items:flex-end}}'
    +'.row.out{{align-self:flex-start;align-items:flex-start}}'
    +'.bbl{{padding:9px 12px;border-radius:13px;font-size:13px;line-height:1.48;word-break:break-word;white-space:pre-wrap}}'
    +'.row.in .bbl{{background:'+CFG.accent+';color:#fff;border-bottom-right-radius:4px}}'
    +'.row.out .bbl{{background:#fff;color:#161614;border:1px solid rgba(22,22,20,.08);border-bottom-left-radius:4px}}'
    +'.tm{{font-size:10px;color:#74726a;margin-top:3px}}'
    +'.ft{{padding:10px;background:#fff;border-top:1px solid rgba(22,22,20,.08);display:flex;gap:8px;align-items:center}}'
    +'.inp{{flex:1;border:1px solid rgba(22,22,20,.14);border-radius:10px;padding:8px 10px;font-size:13px;outline:none}}'
    +'.inp:focus{{border-color:'+CFG.accent+'}}'
    +'.snd{{background:'+CFG.accent+';color:#fff;border:none;border-radius:10px;padding:8px 14px;font-size:12.5px;font-weight:600;cursor:pointer}}';
  shadow.appendChild(style);
  var box=document.createElement('div');
  box.className='box';
  var hd=document.createElement('div');hd.className='hd';
  var hdL=document.createElement('div');
  var hdT=document.createElement('div');hdT.className='hd-t';hdT.textContent=CFG.title;
  var hdS=document.createElement('div');hdS.className='hd-s';hdS.textContent='Powered by Asp Omnichannel';
  hdL.appendChild(hdT);hdL.appendChild(hdS);
  var cls=document.createElement('button');cls.className='cls';cls.textContent='×';
  hd.appendChild(hdL);hd.appendChild(cls);
  var msgs=document.createElement('div');msgs.className='msgs';
  var ft=document.createElement('form');ft.className='ft';
  var inp=document.createElement('input');inp.className='inp';inp.placeholder='输入消息，按 Enter 发送…';
  var snd=document.createElement('button');snd.className='snd';snd.type='submit';snd.textContent='发送';
  ft.appendChild(inp);ft.appendChild(snd);
  box.appendChild(hd);box.appendChild(msgs);box.appendChild(ft);
  var fab=document.createElement('button');fab.className='fab';fab.setAttribute('aria-label',CFG.title);fab.textContent='💬';
  shadow.appendChild(box);shadow.appendChild(fab);
  var open=false,pollTimer=null,lastCount=-1;
  function render(items){{
    msgs.innerHTML='';
    if(!items||!items.length){{
      var w=document.createElement('div');w.className='row out';
      var wb=document.createElement('div');wb.className='bbl';wb.textContent=CFG.welcome;
      w.appendChild(wb);msgs.appendChild(w);
      return;
    }}
    items.forEach(function(m){{
      var r=document.createElement('div');
      r.className='row '+(m.message_type==='incoming'?'in':'out');
      var b=document.createElement('div');b.className='bbl';b.textContent=m.content||'';
      var t=document.createElement('div');t.className='tm';t.textContent=(m.sender_name?m.sender_name+' · ':'')+(m.created_at||'').slice(11,16);
      r.appendChild(b);r.appendChild(t);msgs.appendChild(r);
    }});
    msgs.scrollTop=msgs.scrollHeight;
  }}
  function fetchMsgs(){{
    fetch(CFG.origin+'/api/widget/'+encodeURIComponent(CFG.token)+'/messages?source_id='+encodeURIComponent(visitorId))
      .then(function(r){{return r.json();}})
      .then(function(d){{
        var list=(d&&d.messages)||[];
        if(list.length!==lastCount){{lastCount=list.length;render(list);}}
      }}).catch(function(){{}});
  }}
  function setOpen(v){{
    open=v;
    box.className=open?'box open':'box';
    if(open){{fetchMsgs();if(!pollTimer)pollTimer=setInterval(fetchMsgs,4000);inp.focus();}}
    else if(pollTimer){{clearInterval(pollTimer);pollTimer=null;}}
  }}
  fab.onclick=function(){{setOpen(!open);}};
  cls.onclick=function(){{setOpen(false);}};
  ft.onsubmit=function(e){{
    e.preventDefault();
    var text=(inp.value||'').trim();
    if(!text)return;
    inp.value='';
    fetch(CFG.origin+'/api/widget/'+encodeURIComponent(CFG.token)+'/messages',{{
      method:'POST',
      headers:{{'Content-Type':'application/json'}},
      body:JSON.stringify({{source_id:visitorId,content:text,sender_name:'官网访客'}})
    }}).then(function(){{lastCount=-1;fetchMsgs();}}).catch(function(){{}});
  }};
}})();
"#
    )
}
