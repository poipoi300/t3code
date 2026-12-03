const noop=()=>{};
export class Screencast {
  // `navigation` counts main-frame commits seen on this session. Frames and commits arrive in order on one CDP session, so a
  // frame is tagged with the navigation it was painted for, and a viewer can drop frames from a page it has left.
  // A page that loaded before the viewer attached counts as the first navigation, so its frames name a known URL.
  // Fragment changes that arrive while the page is read (its main frame not yet known) are kept and replayed after it,
  // unless a main-frame commit replaced that document meanwhile.
  constructor(session,options,onFrame,still,onNavigation=noop){Object.assign(this,{session,options,onFrame,still,onNavigation});this.tail=Promise.resolve();this.scale=1;this.motion=false;this.dropped=false;this.recent=[];this.scrolledAt=0;this.frames=new Map();this.sequence=0;this.started=false;this.closed=false;this.paused=false;this.timer=null;this.navigation=0;this.mainFrame=null;this.pageEnabled=false;this.seeding=false;this.within=[];session.on('Page.screencastFrame',frame=>this.frame(frame));session.on('Page.frameNavigated',({frame})=>{if(frame.parentId)return;this.mainFrame=frame.id;this.within.length=0;this.navigated(frame.url+(frame.urlFragment??''));});session.on('Page.navigatedWithinDocument',({frameId,url})=>{if(this.seeding&&this.mainFrame===null){this.within.push({frameId,url});return;}if(frameId===this.mainFrame)this.navigated(url);});}
  navigated(url){if(this.closed)return;this.navigation++;this.onNavigation(this.navigation,url);void this.still().catch(noop);}
  start(scale){this.scale=scale;return this.tail=this.tail.then(async()=>{if(this.closed||this.paused)return;if(!this.pageEnabled){this.pageEnabled=true;await this.session.send('Page.enable').catch(noop);this.seeding=true;const tree=await this.session.send('Page.getFrameTree').catch(noop);this.seeding=false;const main=tree?.frameTree?.frame;this.mainFrame??=main?.id??null;if(this.navigation===0&&typeof main?.url==='string')this.navigated(main.url+(main.urlFragment??''));for(const{frameId,url}of this.within.splice(0))if(frameId===this.mainFrame)this.navigated(url);}await this.session.send('Page.stopScreencast').catch(noop);await this.session.send('Page.startScreencast',{format:'jpeg',quality:scale<1?Math.min(this.options.quality,50):this.options.quality,maxWidth:Math.max(1,Math.round(this.options.maxWidth*scale)),maxHeight:Math.max(1,Math.round(this.options.maxHeight*scale))}).catch(noop);});}
  pause(){this.paused=true;return this.tail=this.tail.then(()=>this.session.send('Page.stopScreencast').catch(noop));}
  resume(){this.paused=false;return this.start(this.scale);}
  frame(frame){
    if(this.closed)return;this.started=true;const arrived=Date.now();if(this.frames.size)this.dropped=true;const id=++this.sequence;this.frames.set(id,{nativeId:frame.sessionId,arrived});
    this.recent.push(arrived);while(this.recent[0]<arrived-300)this.recent.shift();
    if(!this.motion&&this.recent.length>=4&&arrived-this.scrolledAt<300){this.motion=true;void this.start(0.5);}
    else if(this.motion&&arrived-this.scrolledAt>200){this.motion=false;this.recent.length=0;void this.start(1);}
    clearTimeout(this.timer);this.timer=setTimeout(()=>{this.timer=null;if(this.closed||(!this.motion&&!this.dropped))return;this.dropped=false;if(this.motion){this.motion=false;this.recent.length=0;void this.start(1);}void this.still().catch(noop);},200);
    this.onFrame(frame.data,id,this.navigation);
  }
  async ack(id){const frame=this.frames.get(id);if(!frame||frame.acknowledged)return;frame.acknowledged=true;await new Promise(resolve=>setTimeout(resolve,Math.max(0,frame.arrived+100-Date.now())));this.frames.delete(id);if(!this.closed)await this.session.send('Page.screencastFrameAck',{sessionId:frame.nativeId}).catch(noop);}
  close(){this.closed=true;clearTimeout(this.timer);this.frames.clear();}
}
