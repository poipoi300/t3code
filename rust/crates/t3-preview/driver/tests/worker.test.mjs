import {test,after} from "node:test";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import {fileURLToPath} from "node:url";
import playwright from "./playwright-fixture.cjs";
process.env.T3_PREVIEW_PLAYWRIGHT_MODULE=fileURLToPath(new URL("./playwright-fixture.cjs",import.meta.url));
import {EventEmitter} from "node:events";
const directory=await fs.mkdtemp(path.join(os.tmpdir(),"t3-preview-worker-test-"));
process.env.T3_PREVIEW_CONFIG=JSON.stringify({downloadsDir:path.join(directory,"downloads"),profilesDir:path.join(directory,"profiles")});
const {dispatch,tabs,navigate,status,observeNavigation}=await import("../worker.mjs");
after(async()=>{await dispatch({command:"shutdown"});await fs.rm(directory,{recursive:true,force:true});});
function fixture(){
 const calls=[];const session=new EventEmitter();session.send=async(method,input)=>{calls.push([method,input]);return method==="Page.getNavigationHistory"?{currentIndex:0,entries:[{}]}:{result:{value:0}};};
 const page={url:()=>"about:blank",title:async()=>"",viewportSize:()=>({width:1280,height:800}),goto:async(url,input)=>calls.push(["goto",url,input]),goBack:async()=>calls.push(["back"]),goForward:async()=>calls.push(["forward"]),reload:async()=>calls.push(["reload"]),on:()=>{},off:()=>{}};
 const key={threadId:"test",tabId:crypto.randomUUID()};const viewer={id:"viewer",session};
 const tab={key,page,cdp:session,viewers:new Map([[viewer.id,viewer]]),frameSessions:new Map(),downloads:[],controller:null,onChooser:()=>{},chooser:null,dialog:null,closing:false,loading:true,navigationGeneration:3,stoppedGeneration:null,pendingInitialRequestUrl:null,loadError:null,crash:null};tabs.set(JSON.stringify([key.threadId,key.tabId]),tab);
 return {tab,calls,session,send:input=>dispatch({command:"viewerInput",key,viewerId:viewer.id,input}),close:()=>tabs.delete(JSON.stringify([key.threadId,key.tabId]))};
}
test("Stop sends Page.stopLoading and settles blank or committed pages without detaching",async()=>{
 for(const url of ["about:blank","http://localhost:3000/loaded"]){const f=fixture();try{f.tab.page.url=()=>url;await f.send({type:"stopLoading"});assert.equal(f.tab.loading,false);assert.equal(f.tab.stoppedGeneration,3);assert(f.calls.some(([method])=>method==="Page.stopLoading"));assert.equal(f.tab.viewers.size,1);}finally{f.close();}}
});
test("find runs a bounded search in an isolated world and replies only to its viewer", async t => {
  const f = fixture();
  try {
    const responses = [];
    const original = process.stdout.write.bind(process.stdout);
    t.mock.method(process.stdout, "write", (data, ...args) => {
      if (typeof data !== "string" || !data.startsWith('{"event":"viewer"')) return original(data, ...args);
      responses.push(JSON.parse(data));
      args.at(-1)();
      return true;
    });
    f.session.send = async (method, input) => {
      f.calls.push([method, input]);
      if (method === "Page.getFrameTree") return {frameTree: {frame: {id: "root"}}};
      if (method === "Page.createIsolatedWorld") return {executionContextId: 3};
      return {result: {value: true}};
    };
    await f.send({type: "findInPage", query: "x".repeat(201), requestId: 1, forward: true, newSession: true});
    assert.equal(f.calls.length, 0);
    const query = 'needle " followed by \\ and 😀';
    await f.send({type: "findInPage", query, requestId: 2, forward: false, newSession: true});
    const find = f.calls.find(([method]) => method === "Runtime.evaluate")?.[1];
    assert.equal(find?.contextId, 3);
    assert(find.timeout > 0);
    assert(find.expression.includes(JSON.stringify(query)));
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(responses.map(({viewerId, output}) => [viewerId, output]), [
      ["viewer", {type: "findInPageResult", requestId: 2, found: true}],
    ]);
    await f.send({type: "stopFindInPage"});
    assert.equal(f.calls.filter(([method]) => method === "Runtime.evaluate").length, 2);
  } finally {
    f.close();
  }
});
test("all viewer navigation paths probe the renderer before navigating and skip dialogs",async()=>{
 for(const input of [{type:"navigate",url:"http://localhost:3000"},{type:"history",delta:-1},{type:"history",delta:1},{type:"reload"},{type:"reload",ignoreCache:true}]){const f=fixture();try{await f.send(input);assert.equal(f.calls[0][0],"Runtime.evaluate");assert(f.calls.length>1);f.calls.length=0;f.tab.dialog={};await f.send(input);assert.notEqual(f.calls[0][0],"Runtime.evaluate");}finally{f.close();}}
});
test("agent navigation charges a bounded renderer probe before goto",async t=>{
 let now=1000;t.mock.method(performance,"now",()=>now);const f=fixture();try{f.tab.page.waitForLoadState=async()=>{};const original=f.session.send;f.session.send=async(method,input)=>{if(method==="Runtime.evaluate")now+=40;return original(method,input);};await navigate(f.tab,{url:"http://localhost:3000",timeoutMs:100});assert.equal(f.calls[0][0],"Runtime.evaluate");assert.equal(f.calls.find(([method])=>method==="goto")[2].timeout,60);}finally{f.close();}
});
test("crash status survives blank replacement and a reload uses the full original URL",async()=>{
 const f=fixture();try{f.tab.loading=false;f.tab.crash={url:"http://localhost:3000/redacted",code:-2,description:"Page crashed"};f.tab.crashedUrl="http://localhost:3000/"+"x".repeat(2200);const state=await status(f.tab);assert.deepEqual(state.loadError,f.tab.crash);assert.equal(state.url,f.tab.crash.url);await f.send({type:"reload"});assert.equal(f.calls.find(([method])=>method==="goto")[1],f.tab.crashedUrl);}finally{f.close();}
});

test("Stop settles an initial request emitted before or after it without leaving an aborted timer",async()=>{
 for(const late of [false,true])for(const abort of [false,true]){
  const f=fixture();try{const events=new EventEmitter(),frame={};Object.assign(f.tab.page,{on:(name,fn)=>events.on(name,fn),mainFrame:()=>frame});f.tab.networkEntries=[];f.tab.pendingInitialRequestUrl="http://localhost:3000/initial";observeNavigation(f.tab);
   const request={isNavigationRequest:()=>true,frame:()=>frame,url:()=>"http://localhost:3000/initial#hash",method:()=>"GET",failure:()=>({errorText:"net::ERR_ABORTED"})};
   if(!late)events.emit("request",request);await f.send({type:"stopLoading"});if(late)events.emit("request",request);if(abort)events.emit("requestfailed",request);
   assert.equal(f.tab.loading,false);assert.equal(f.tab.aborted,null);assert.equal(f.tab.pendingInitialRequestUrl,null);
   await f.send({type:"navigate",url:"http://localhost:3000/initial"});events.emit("request",request);assert.equal(f.tab.loading,true);
  }finally{f.close();}
 }
});

test("initial appearance precedes goto and a pending initial navigation permits Stop",async()=>{
 playwright.reset();playwright.holdNavigation=true;
 const snapshot={threadId:"initial",tabId:"initial",profileId:null,headless:true,automationOwner:null,viewport:{_tag:"freeform",width:1200,height:900},colorScheme:"dark",zoomFactor:1.25,navStatus:{_tag:"Loading",url:"http://localhost:3000/start"}};
 const state=await dispatch({command:"open",snapshot,isolated:true});
 const page=playwright.pages[0];await page.gotoStarted.promise;const navigationIndex=playwright.trace.findIndex(([method])=>method==="goto");
 assert(navigationIndex>=0);assert(playwright.trace.slice(0,navigationIndex).some(([method,input])=>method==="media"&&input.colorScheme==="dark"));assert(playwright.trace.slice(0,navigationIndex).some(([method,input])=>method==="Emulation.setDeviceMetricsOverride"&&input.width===960));
 assert.equal(state.initialPending,true);assert.equal(state.loading,true);
 const key={threadId:"initial",tabId:"initial"};const tab=tabs.get(JSON.stringify([key.threadId,key.tabId]));tab.viewers.set("stop",{id:"stop",session:tab.cdp});
 await dispatch({command:"viewerInput",key,viewerId:"stop",input:{type:"stopLoading"}});assert.equal(tab.loading,false);
 tab.viewers.clear();page.navigation.resolve();await tab.initialNavigation;await dispatch({command:"close",key});
});

test("copy and cut reply to the requesting viewer with the gesture ID, including an empty selection",async t=>{
 const f=fixture();
 try {
  const responses=[];
  const original=process.stdout.write.bind(process.stdout);
  t.mock.method(process.stdout,"write",(data,...args)=>{
   if(typeof data!=="string" || !data.startsWith('{"event":"viewer"'))return original(data,...args);
   responses.push(JSON.parse(data));
   args.at(-1)();
   return true;
  });
  f.tab.copyReads=Promise.resolve();
  f.tab.viewers.get("viewer").pressedKeys=new Map();
  let text="copied text";
  const send=f.session.send;
  f.session.send=async(method,input)=>{
   if(method==="Page.getFrameTree")return {frameTree:{frame:{id:"root"}}};
   if(method==="Runtime.evaluate")return {result:{value:text}};
   return send(method,input);
  };
  for(const [key,requestId,selection] of [["c","first","copied text"],["x","second",""],["c",null,""],["c",null,"legacy"]]){
   text=selection;
   await f.send({type:"key",action:"down",key,modifiers:2,...(requestId?{requestId}:{})});
   await f.tab.copyReads;
  }
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(responses.map(({viewerId,output})=>[viewerId,output]),[
   ["viewer",{type:"clipboard",text:"copied text",requestId:"first"}],
   ["viewer",{type:"clipboard",text:"",requestId:"second"}],
   ["viewer",{type:"clipboard",text:"legacy"}],
  ]);
 }finally{f.close();}
});
test("a viewer attached after the page loaded is told the page's navigation before its first frame",async t=>{
 playwright.reset();
 const events=[];const original=process.stdout.write.bind(process.stdout);
 t.mock.method(process.stdout,"write",(data,...args)=>{if(typeof data!=="string"||!data.startsWith('{"event":"viewer"'))return original(data,...args);events.push(JSON.parse(data).output);args.find(arg=>typeof arg==="function")?.();return true;});
 const snapshot={threadId:"loaded",tabId:"loaded",profileId:null,headless:true,automationOwner:"agent",viewport:{_tag:"freeform",width:1280,height:800},colorScheme:"dark",zoomFactor:1,navStatus:{_tag:"Loading",url:"https://example.com/start"}};
 await dispatch({command:"open",snapshot,isolated:true});
 const key={threadId:"loaded",tabId:"loaded"};const tab=tabs.get(JSON.stringify([key.threadId,key.tabId]));await tab.initialNavigation;
 await dispatch({command:"viewerAttach",key,viewerId:"late"});
 tab.viewers.get("late").session.emit("Page.screencastFrame",{data:"ZnJhbWU=",sessionId:7,metadata:{}});
 await new Promise(resolve=>setTimeout(resolve,30));
 const kinds=events.filter(event=>event.type==="navigation"||event.type==="frame").map(event=>[event.type,event.navigationId,event.url]);
 assert.deepEqual(kinds[0],["navigation",1,"https://example.com/start"]);
 assert(kinds.slice(1).every(([type,navigationId])=>type==="frame"&&navigationId===1),JSON.stringify(kinds));
 assert(kinds.some(([type])=>type==="frame"));
 await dispatch({command:"close",key});
});
