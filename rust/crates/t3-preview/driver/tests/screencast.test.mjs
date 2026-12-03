import {test} from 'node:test';
import assert from 'node:assert/strict';
import {Screencast} from '../screencast.mjs';
function fixture(){const sent=[],frames=[],listeners=new Map();let stills=0;const stream=new Screencast({send:async(method,params)=>{sent.push([method,params]);},on:(type,fn)=>listeners.set(type,fn)},{quality:70,maxWidth:1280,maxHeight:800},(data,id)=>frames.push([data,id]),async()=>{stills++;});return {stream,sent,frames,frame:id=>listeners.get('Page.screencastFrame')({sessionId:id,data:'frame'}),get stills(){return stills;}};}
test('scrolling bursts reduce quality and dimensions, then settle to a sharp still',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const f=fixture();await f.stream.start(1);f.stream.scrolledAt=Date.now();
  for(let id=1;id<=4;id++)f.frame(id);await f.stream.tail;
  assert.deepEqual(f.sent.at(-1),['Page.startScreencast',{format:'jpeg',quality:50,maxWidth:640,maxHeight:400}]);
  t.mock.timers.tick(200);await f.stream.tail;
  assert.deepEqual(f.sent.at(-1),['Page.startScreencast',{format:'jpeg',quality:70,maxWidth:1280,maxHeight:800}]);assert.equal(f.stills,1);assert.equal(f.frames.length,4);f.stream.close();
});
test('each frame ACK is paced and sent once with the original Chromium id',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const f=fixture();f.frame(99);const ack=f.stream.ack(1);await f.stream.ack(1);
  assert.deepEqual(f.sent,[]);t.mock.timers.tick(100);await ack;assert.deepEqual(f.sent,[['Page.screencastFrameAck',{sessionId:99}]]);assert.equal(f.stream.frames.size,0);f.stream.close();
});
test('capture pause serializes restarts and disconnect cancels settle stills',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const f=fixture();await f.stream.start(1);await f.stream.pause();const count=f.sent.length;await f.stream.start(0.5);assert.equal(f.sent.length,count);
  await f.stream.resume();assert.equal(f.sent.at(-1)[1].maxWidth,640);f.frame(1);f.frame(2);f.stream.close();t.mock.timers.tick(200);assert.equal(f.stills,0);
});
function navigationFixture(){const sent=[],frames=[],navigations=[],listeners=new Map();let stills=0;const session={send:async(method,params)=>{sent.push([method,params]);return method==='Page.getFrameTree'?{frameTree:{frame:{id:'main'}}}:{};},on:(type,fn)=>listeners.set(type,fn)};const stream=new Screencast(session,{quality:70,maxWidth:1280,maxHeight:800},(data,id,navigation)=>frames.push({id,navigation}),async()=>{stills++;},(navigation,url)=>navigations.push({navigation,url}));const emit=(type,event)=>listeners.get(type)(event);return {stream,sent,frames,navigations,emit,frame:id=>emit('Page.screencastFrame',{sessionId:id,data:'frame'}),get stills(){return stills;}};}
test('frames carry the navigation committed on the same session, and a main-frame commit starts a new one',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const f=navigationFixture();await f.stream.start(1);
  assert.deepEqual(f.sent.slice(0,2).map(([method])=>method),['Page.enable','Page.getFrameTree']);
  f.frame(1);
  f.emit('Page.frameNavigated',{frame:{id:'child',parentId:'main',url:'https://ads.example/'}});
  f.frame(2);
  f.emit('Page.frameNavigated',{frame:{id:'main',url:'https://example.com/next',urlFragment:'#top'}});
  f.frame(3);
  assert.deepEqual(f.frames,[{id:1,navigation:0},{id:2,navigation:0},{id:3,navigation:1}]);
  assert.deepEqual(f.navigations,[{navigation:1,url:'https://example.com/next#top'}]);
  assert.equal(f.stills,1,'a commit asks for a fresh frame of the new page');
  await f.stream.start(1);
  assert.equal(f.sent.filter(([method])=>method==='Page.enable').length,1,'the Page domain is enabled once');
  f.stream.close();
});
test('same-document navigation of the main frame counts, other frames do not',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const f=navigationFixture();await f.stream.start(1);
  f.emit('Page.navigatedWithinDocument',{frameId:'child',url:'https://example.com/frame#x'});
  f.emit('Page.navigatedWithinDocument',{frameId:'main',url:'https://example.com/#route'});
  f.frame(1);
  assert.deepEqual(f.navigations,[{navigation:1,url:'https://example.com/#route'}]);
  assert.deepEqual(f.frames,[{id:1,navigation:1}]);
  f.stream.close();
});
test('a viewer attached to a page that already loaded learns its navigation and URL before any frame',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const sent=[],frames=[],navigations=[],listeners=new Map();let stills=0;
  const session={send:async(method,params)=>{sent.push([method,params]);return method==='Page.getFrameTree'?{frameTree:{frame:{id:'main',url:'https://example.com/start',urlFragment:'#a'}}}:{};},on:(type,fn)=>listeners.set(type,fn)};
  const stream=new Screencast(session,{quality:70,maxWidth:1280,maxHeight:800},(data,id,navigation)=>frames.push({id,navigation}),async()=>{stills++;},(navigation,url)=>navigations.push({navigation,url}));
  await stream.start(1);
  listeners.get('Page.screencastFrame')({sessionId:1,data:'frame'});
  assert.deepEqual(navigations,[{navigation:1,url:'https://example.com/start#a'}]);
  assert.deepEqual(frames,[{id:1,navigation:1}],'no frame is tagged with a navigation the viewer was never told about');
  const index=method=>sent.findIndex(([name])=>name===method);
  assert.ok(index('Page.getFrameTree')<index('Page.startScreencast'),'the page is known before frames start');
  listeners.get('Page.frameNavigated')({frame:{id:'main',url:'https://example.com/next'}});
  assert.deepEqual(navigations.at(-1),{navigation:2,url:'https://example.com/next'});
  stream.close();
});
test('a fragment navigation that arrives while the page is being read is not lost to the seed',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const navigations=[],frames=[],listeners=new Map();let resolveTree;
  const session={send:(method)=>method==='Page.getFrameTree'?new Promise(resolve=>{resolveTree=resolve;}):Promise.resolve({}),on:(type,fn)=>listeners.set(type,fn)};
  const stream=new Screencast(session,{quality:70,maxWidth:1280,maxHeight:800},(data,id,navigation)=>frames.push({id,navigation}),async()=>{},(navigation,url)=>navigations.push({navigation,url}));
  const starting=stream.start(1);
  while(!resolveTree)await Promise.resolve();
  // The main frame is not known yet: one of a child frame and one of the page arrive now.
  listeners.get('Page.navigatedWithinDocument')({frameId:'child',url:'https://ads.example/#x'});
  listeners.get('Page.navigatedWithinDocument')({frameId:'main',url:'https://spa.test/#after'});
  resolveTree({frameTree:{frame:{id:'main',url:'https://spa.test/',urlFragment:'#before'}}});
  await starting;
  listeners.get('Page.screencastFrame')({sessionId:1,data:'frame'});
  assert.deepEqual(navigations,[{navigation:1,url:'https://spa.test/#before'},{navigation:2,url:'https://spa.test/#after'}]);
  assert.deepEqual(frames,[{id:1,navigation:2}],'frames name the page as it is now');
  // Read once: a later fragment change of the page counts as usual, a child's does not.
  listeners.get('Page.navigatedWithinDocument')({frameId:'child',url:'https://ads.example/#y'});
  listeners.get('Page.navigatedWithinDocument')({frameId:'main',url:'https://spa.test/#later'});
  assert.deepEqual(navigations.at(-1),{navigation:3,url:'https://spa.test/#later'});
  stream.close();
});
test('a commit while the page is being read supersedes fragment changes of the page it replaced',async t=>{
  t.mock.timers.enable({apis:['Date','setTimeout'],now:1000});const navigations=[],listeners=new Map();let resolveTree;
  const session={send:(method)=>method==='Page.getFrameTree'?new Promise(resolve=>{resolveTree=resolve;}):Promise.resolve({}),on:(type,fn)=>listeners.set(type,fn)};
  const stream=new Screencast(session,{quality:70,maxWidth:1280,maxHeight:800},()=>{},async()=>{},(navigation,url)=>navigations.push({navigation,url}));
  const starting=stream.start(1);
  while(!resolveTree)await Promise.resolve();
  listeners.get('Page.navigatedWithinDocument')({frameId:'main',url:'https://old.test/#gone'});
  listeners.get('Page.frameNavigated')({frame:{id:'main',url:'https://new.test/'}});
  resolveTree({frameTree:{frame:{id:'main',url:'https://new.test/'}}});
  await starting;
  assert.deepEqual(navigations,[{navigation:1,url:'https://new.test/'}]);
  stream.close();
});
