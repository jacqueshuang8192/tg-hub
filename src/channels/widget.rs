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
  var PROFILE_KEY='asp_widget_profile_'+CFG.token;
  var SEEN_KEY='asp_widget_seen_'+CFG.token;
  function getVisitorId(){{
    try{{
      var v=localStorage.getItem(STORE_KEY);
      if(v&&v.length>=8)return v;
      v='wv_'+Math.random().toString(36).slice(2,10)+Date.now().toString(36);
      localStorage.setItem(STORE_KEY,v);
      return v;
    }}catch(_){{return 'wv_'+Math.random().toString(36).slice(2,12);}}
  }}
  function loadProfile(){{
    try{{
      var raw=localStorage.getItem(PROFILE_KEY);
      if(raw){{var p=JSON.parse(raw);if(p&&typeof p==='object')return {{name:String(p.name||''),phone:String(p.phone||''),email:String(p.email||'')}};}}
    }}catch(_){{}}
    return {{name:'',phone:'',email:''}};
  }}
  function saveProfile(p){{
    profile={{name:String(p.name||'').trim().slice(0,40),phone:String(p.phone||'').trim().slice(0,32),email:String(p.email||'').trim().slice(0,120)}};
    try{{localStorage.setItem(PROFILE_KEY,JSON.stringify(profile));}}catch(_){{}}
  }}
  var visitorId=getVisitorId();
  var profile=loadProfile();
  var seenOutCount=0;
  try{{seenOutCount=parseInt(localStorage.getItem(SEEN_KEY)||'0',10)||0;}}catch(_){{}}
  var host=document.createElement('div');
  host.id='asp-live-widget-root';
  document.body.appendChild(host);
  var shadow=host.attachShadow?host.attachShadow({{mode:'open'}}):host;
  var style=document.createElement('style');
  style.textContent=
    ':host{{all:initial;font-family:-apple-system,BlinkMacSystemFont,"PingFang SC","Segoe UI",sans-serif}}'
    +'.fab{{position:fixed;right:20px;bottom:20px;z-index:2147483000;width:54px;height:54px;border-radius:16px;border:none;cursor:pointer;background:'+CFG.accent+';color:#fff;box-shadow:0 12px 32px rgba(0,0,0,.22);display:flex;align-items:center;justify-content:center;font-size:22px;transition:transform .18s ease}}'
    +'.fab:hover{{transform:translateY(-2px)}}'
    +'.badge{{position:absolute;top:-5px;right:-5px;min-width:18px;height:18px;padding:0 5px;border-radius:99px;background:#e11d48;color:#fff;font-size:10.5px;font-weight:700;display:none;align-items:center;justify-content:center;box-shadow:0 2px 8px rgba(0,0,0,.25)}}'
    +'.badge.show{{display:flex}}'
    +'.box{{position:fixed;right:20px;bottom:86px;z-index:2147483000;width:360px;max-width:calc(100vw - 24px);height:520px;max-height:calc(100vh - 110px);background:#fff;border-radius:18px;box-shadow:0 24px 64px rgba(0,0,0,.22);border:1px solid rgba(22,22,20,.08);display:none;flex-direction:column;overflow:hidden}}'
    +'.box.open{{display:flex}}'
    +'.hd{{padding:13px 15px;background:'+CFG.accent+';color:#fff;display:flex;align-items:center;justify-content:space-between;gap:8px}}'
    +'.hd-t{{font-size:14.5px;font-weight:700;letter-spacing:-0.01em}}'
    +'.hd-s{{font-size:11px;opacity:.88;margin-top:2px}}'
    +'.hd-r{{display:flex;align-items:center;gap:6px}}'
    +'.hd-btn{{background:rgba(255,255,255,.18);border:none;color:#fff;height:28px;padding:0 9px;border-radius:8px;cursor:pointer;font-size:11.5px;font-weight:600}}'
    +'.cls{{background:rgba(255,255,255,.18);border:none;color:#fff;width:28px;height:28px;border-radius:8px;cursor:pointer;font-size:16px}}'
    +'.lead{{display:none;padding:10px 12px;background:#faf9f5;border-bottom:1px solid rgba(22,22,20,.08);gap:6px;flex-direction:column}}'
    +'.lead.show{{display:flex}}'
    +'.lead-row{{display:flex;gap:6px}}'
    +'.lead input{{flex:1;min-width:0;border:1px solid rgba(22,22,20,.14);border-radius:8px;padding:6px 8px;font-size:12px;background:#fff;outline:none}}'
    +'.lead-ok{{background:'+CFG.accent+';color:#fff;border:none;border-radius:8px;padding:5px 10px;font-size:11.5px;font-weight:600;cursor:pointer}}'
    +'.msgs{{flex:1;overflow-y:auto;padding:14px;background:#f5f3ee;display:flex;flex-direction:column;gap:8px}}'
    +'.row{{display:flex;flex-direction:column;max-width:84%}}'
    +'.row.in{{align-self:flex-end;align-items:flex-end}}'
    +'.row.out{{align-self:flex-start;align-items:flex-start}}'
    +'.bbl{{padding:9px 12px;border-radius:13px;font-size:13px;line-height:1.48;word-break:break-word;white-space:pre-wrap}}'
    +'.row.in .bbl{{background:'+CFG.accent+';color:#fff;border-bottom-right-radius:4px}}'
    +'.row.out .bbl{{background:#fff;color:#161614;border:1px solid rgba(22,22,20,.08);border-bottom-left-radius:4px}}'
    +'.tm{{font-size:10px;color:#74726a;margin-top:3px}}'
    +'.atts{{margin-top:6px;display:flex;flex-direction:column;gap:4px}}'
    +'.att-lnk{{font-size:11.5px;text-decoration:underline;color:inherit;opacity:.92;word-break:break-all}}'
    +'.att-img{{max-width:100%;max-height:160px;border-radius:8px;margin-top:4px;display:block}}'
    +'.csat{{display:none;padding:10px 12px;background:#fffbeb;border-top:1px solid rgba(217,119,6,.22);flex-direction:column;gap:6px}}'
    +'.csat.show{{display:flex}}'
    +'.csat-t{{font-size:11.5px;font-weight:600;color:#92400e}}'
    +'.csat-stars{{display:flex;gap:4px;align-items:center}}'
    +'.csat-star{{background:none;border:none;cursor:pointer;font-size:20px;line-height:1;padding:2px;color:#d6d3d1;transition:transform .12s}}'
    +'.csat-star.on{{color:#f59e0b;transform:scale(1.08)}}'
    +'.csat-row{{display:flex;gap:6px}}'
    +'.csat-inp{{flex:1;min-width:0;border:1px solid rgba(22,22,20,.14);border-radius:8px;padding:5px 8px;font-size:11.5px;background:#fff;outline:none}}'
    +'.csat-btn{{background:'+CFG.accent+';color:#fff;border:none;border-radius:8px;padding:5px 10px;font-size:11.5px;font-weight:600;cursor:pointer}}'
    +'.csat-done{{font-size:11.5px;font-weight:600;color:#0f766e}}'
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
  var hdR=document.createElement('div');hdR.className='hd-r';
  var leadBtn=document.createElement('button');leadBtn.className='hd-btn';leadBtn.type='button';leadBtn.textContent='留联系方式';
  var cls=document.createElement('button');cls.className='cls';cls.type='button';cls.textContent='×';
  hdR.appendChild(leadBtn);hdR.appendChild(cls);
  hd.appendChild(hdL);hd.appendChild(hdR);

  var leadBar=document.createElement('div');leadBar.className='lead';
  var lRow1=document.createElement('div');lRow1.className='lead-row';
  var lName=document.createElement('input');lName.placeholder='您的称呼';lName.value=profile.name;
  var lPhone=document.createElement('input');lPhone.placeholder='手机号(+86...)';lPhone.value=profile.phone;
  lRow1.appendChild(lName);lRow1.appendChild(lPhone);
  var lRow2=document.createElement('div');lRow2.className='lead-row';
  var lEmail=document.createElement('input');lEmail.placeholder='邮箱（可选）';lEmail.value=profile.email;
  var lSave=document.createElement('button');lSave.className='lead-ok';lSave.type='button';lSave.textContent='保存';
  lRow2.appendChild(lEmail);lRow2.appendChild(lSave);
  leadBar.appendChild(lRow1);leadBar.appendChild(lRow2);

  var msgs=document.createElement('div');msgs.className='msgs';
  var csatBar=document.createElement('div');csatBar.className='csat';
  var csatTitle=document.createElement('div');csatTitle.className='csat-t';csatTitle.textContent='会话已解决，欢迎为本次客服体验打分：';
  var csatStars=document.createElement('div');csatStars.className='csat-stars';
  var csatStarBtns=[],csatPicked=5,csatSentRating=0;
  for(var si=1;si<=5;si++){{
    (function(val){{
      var sb=document.createElement('button');sb.type='button';sb.className='csat-star on';sb.textContent='★';sb.setAttribute('aria-label',val+' 星');
      sb.onclick=function(){{csatPicked=val;paintStars();}};
      csatStarBtns.push(sb);csatStars.appendChild(sb);
    }})(si);
  }}
  function paintStars(){{for(var i=0;i<csatStarBtns.length;i++){{csatStarBtns[i].className=i<csatPicked?'csat-star on':'csat-star';}}}}
  var csatRow=document.createElement('div');csatRow.className='csat-row';
  var csatInp=document.createElement('input');csatInp.className='csat-inp';csatInp.placeholder='一句话评价（可选）…';
  var csatBtn=document.createElement('button');csatBtn.className='csat-btn';csatBtn.type='button';csatBtn.textContent='提交评价';
  csatRow.appendChild(csatInp);csatRow.appendChild(csatBtn);
  var csatDone=document.createElement('div');csatDone.className='csat-done';csatDone.style.display='none';
  csatBar.appendChild(csatTitle);csatBar.appendChild(csatStars);csatBar.appendChild(csatRow);csatBar.appendChild(csatDone);
  var ft=document.createElement('form');ft.className='ft';
  var inp=document.createElement('input');inp.className='inp';inp.placeholder='输入消息，按 Enter 发送…';
  var snd=document.createElement('button');snd.className='snd';snd.type='submit';snd.textContent='发送';
  ft.appendChild(inp);ft.appendChild(snd);
  box.appendChild(hd);box.appendChild(leadBar);box.appendChild(msgs);box.appendChild(csatBar);box.appendChild(ft);
  var fab=document.createElement('button');fab.className='fab';fab.setAttribute('aria-label',CFG.title);fab.textContent='💬';
  var badge=document.createElement('span');badge.className='badge';fab.appendChild(badge);
  shadow.appendChild(box);shadow.appendChild(fab);

  var open=false,pollTimer=null,bgTimer=null,lastCount=-1,hasInteracted=false;
  function updateBadge(n){{
    if(n>0&&!open){{badge.textContent=n>9?'9+':String(n);badge.className='badge show';}}
    else{{badge.className='badge';}}
  }}
  function syncLeadBtn(){{
    leadBtn.textContent=(profile.name||profile.phone)?'已留资 ✓':'留联系方式';
  }}
  syncLeadBtn();
  leadBtn.onclick=function(){{
    leadBar.className=leadBar.className.indexOf('show')>=0?'lead':'lead show';
  }};
  lSave.onclick=function(){{
    saveProfile({{name:lName.value,phone:lPhone.value,email:lEmail.value}});
    syncLeadBtn();
    leadBar.className='lead';
  }};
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
      if(m.attachments&&m.attachments.length){{
        var aw=document.createElement('div');aw.className='atts';
        for(var ai=0;ai<m.attachments.length;ai++){{
          var att=m.attachments[ai];
          if(!att||!att.url||!/^https?:\/\//i.test(String(att.url)))continue;
          if(att.kind==='image'){{
            var img=document.createElement('img');img.className='att-img';img.src=att.url;img.alt=att.name||'image';
            aw.appendChild(img);
          }}
          var a=document.createElement('a');a.className='att-lnk';a.href=att.url;a.target='_blank';a.rel='noopener noreferrer';
          a.textContent='📎 '+(att.name||att.kind||'附件');
          aw.appendChild(a);
        }}
        if(aw.childNodes.length)b.appendChild(aw);
      }}
      var t=document.createElement('div');t.className='tm';t.textContent=(m.sender_name?m.sender_name+' · ':'')+(m.created_at||'').slice(11,16);
      r.appendChild(b);r.appendChild(t);msgs.appendChild(r);
    }});
    msgs.scrollTop=msgs.scrollHeight;
  }}
  function syncCsatUi(status,rating){{
    var r=Number(rating||csatSentRating||0);
    if(r>0){{
      csatBar.className='csat show';
      csatTitle.style.display='none';csatStars.style.display='none';csatRow.style.display='none';
      csatDone.style.display='block';csatDone.textContent='感谢您的 '+r+' 星满意度评价 ✓';
    }}else if(status==='resolved'){{
      csatBar.className='csat show';
      csatTitle.style.display='block';csatStars.style.display='flex';csatRow.style.display='flex';
      csatDone.style.display='none';
    }}else{{
      csatBar.className='csat';
    }}
  }}
  csatBtn.onclick=function(){{
    csatBtn.disabled=true;
    fetch(CFG.origin+'/api/widget/'+encodeURIComponent(CFG.token)+'/csat',{{
      method:'POST',
      headers:{{'Content-Type':'application/json'}},
      body:JSON.stringify({{source_id:visitorId,rating:csatPicked,feedback:(csatInp.value||'').trim()}})
    }}).then(function(r){{return r.json();}}).then(function(d){{
      if(d&&d.ok){{csatSentRating=csatPicked;syncCsatUi('resolved',csatPicked);}}
    }}).catch(function(){{}}).finally(function(){{csatBtn.disabled=false;}});
  }};
  function fetchMsgs(){{
    fetch(CFG.origin+'/api/widget/'+encodeURIComponent(CFG.token)+'/messages?source_id='+encodeURIComponent(visitorId))
      .then(function(r){{return r.json();}})
      .then(function(d){{
        var list=(d&&d.messages)||[];
        syncCsatUi(d&&d.conversation_status,d&&d.csat_rating);
        var outCnt=0;
        for(var i=0;i<list.length;i++){{if(list[i].message_type==='outgoing')outCnt++;}}
        if(open){{
          seenOutCount=outCnt;
          try{{localStorage.setItem(SEEN_KEY,String(seenOutCount));}}catch(_){{}}
          updateBadge(0);
        }}else if(outCnt>seenOutCount){{
          updateBadge(outCnt-seenOutCount);
        }}
        if(list.length!==lastCount){{lastCount=list.length;render(list);}}
      }}).catch(function(){{}});
  }}
  function setOpen(v){{
    open=Boolean(v);
    box.className=open?'box open':'box';
    if(open){{
      updateBadge(0);
      fetchMsgs();
      if(!pollTimer)pollTimer=setInterval(fetchMsgs,4000);
      inp.focus();
    }}else{{
      if(pollTimer){{clearInterval(pollTimer);pollTimer=null;}}
      if(hasInteracted&&!bgTimer)bgTimer=setInterval(fetchMsgs,15000);
    }}
  }}
  fab.onclick=function(){{setOpen(!open);}};
  cls.onclick=function(){{setOpen(false);}};
  ft.onsubmit=function(e){{
    e.preventDefault();
    var text=(inp.value||'').trim();
    if(!text)return;
    inp.value='';
    hasInteracted=true;
    fetch(CFG.origin+'/api/widget/'+encodeURIComponent(CFG.token)+'/messages',{{
      method:'POST',
      headers:{{'Content-Type':'application/json'}},
      body:JSON.stringify({{
        source_id:visitorId,
        content:text,
        sender_name:profile.name||'官网访客',
        phone:profile.phone||'',
        email:profile.email||''
      }})
    }}).then(function(){{lastCount=-1;fetchMsgs();}}).catch(function(){{}});
  }};
  window.AspWidget={{
    open:function(){{setOpen(true);}},
    close:function(){{setOpen(false);}},
    toggle:function(){{setOpen(!open);}},
    setUser:function(u){{
      if(!u||typeof u!=='object')return;
      saveProfile({{name:u.name||profile.name,phone:u.phone||profile.phone,email:u.email||profile.email}});
      lName.value=profile.name;lPhone.value=profile.phone;lEmail.value=profile.email;
      syncLeadBtn();
    }}
  }};
}})();
"#
    )
}
