// Focused HTTP/state contracts, without a browser or dependencies.
const fs=require('node:fs'),vm=require('node:vm'),assert=require('node:assert/strict'),path=require('node:path');
const html=fs.readFileSync(path.join(__dirname,'../../frontend/photos/index.html'),'utf8');
for(const match of html.matchAll(/<script>([\s\S]*?)<\/script>/g))new vm.Script(match[1]);
const pendingImage={complete:true,classes:new Set(),listeners:{},dataset:{media:'pending'},
 closest(){return null},hasAttribute(){return false},addEventListener(type,listener){this.listeners[type]=listener}};
const cachedImage={...pendingImage,classes:new Set(),hasAttribute(){return true},naturalWidth:300};
for(const image of [pendingImage,cachedImage])image.classList={add:name=>image.classes.add(name)};
vm.runInNewContext(html.slice(html.indexOf('function showImageFailure'), html.indexOf('let tooltipTimer'))+'\nprepareImages();',
 {$:()=>({querySelectorAll:selector=>selector==='.photo-grid'?[]:[pendingImage,cachedImage]}),getComputedStyle:()=>({getPropertyValue:()=>160}),document:{documentElement:{}}});
assert.deepEqual([...pendingImage.classes],[]);
pendingImage.listeners.load();
assert.deepEqual([...pendingImage.classes],['is-loaded','is-arriving']);
assert.deepEqual([...cachedImage.classes],['is-loaded']);
const thumbnailCode=html.slice(html.indexOf('function restoreThumbnailSize'),html.indexOf("document.addEventListener('click',async event=>",html.indexOf('function restoreThumbnailSize')));
assert(html.includes('aspect-ratio:4/3'));
let savedThumbnail='240',renderedThumbnail;
const thumbnailInput={value:'150'};
const thumbnailContext=vm.createContext({
 $:id=>id==='thumbnail-size'?thumbnailInput:{querySelectorAll:()=>[]},
 document:{documentElement:{style:{setProperty(_,value){renderedThumbnail=value}}}},
 localStorage:{getItem(){return savedThumbnail},setItem(_,value){savedThumbnail=value}},
 reducedMotion:{matches:true}
 ,layoutPhotoGrid(){}
});
vm.runInContext(thumbnailCode+';restoreThumbnailSize()',thumbnailContext);
assert.equal(renderedThumbnail,'240px');
vm.runInContext('thumbnailSize(220)',thumbnailContext);
assert.equal(savedThumbnail,'220');
thumbnailInput.value='150';vm.runInContext('restoreThumbnailSize()',thumbnailContext);
assert.equal(thumbnailInput.value,'220');
savedThumbnail='invalid';vm.runInContext('restoreThumbnailSize()',thumbnailContext);
assert.equal(thumbnailInput.value,'220');
assert(!html.includes('data-route="imports"')&&!html.includes('Importaciones'));
assert(html.includes('<div class="photo-tools-middle"><!-- SANTOLV_UPLOAD_PHOTO --></div>'));
for(const id of ['viewer','viewer-image','info-dialog','file-input','photo-inspector'])assert(html.includes(`id="${id}"`),id);
const client=html.slice(html.indexOf('const API_ORIGIN=')).split('</script>')[0].replace(/route\(\);\s*$/,'');
const requests=[],photos=[{id:'photo',revision:4,favorite:false}],elements=new Map();
const $=id=>{if(!elements.has(id))elements.set(id,{hidden:true,value:'',addEventListener(){}});return elements.get(id)};
let reply={ok:true,status:200,data:{revision:5,favorite:true}};
const context=vm.createContext({Headers,Blob,AbortSignal,ArrayBuffer,Uint8Array,URL,crypto:require('node:crypto').webcrypto,console,setTimeout,photos,albums:[],
 state:{route:'photos',selected:new Set()},$,render(){},updateViewer(){},notify(){},route(){},restoreThumbnailSize(){},layoutPhotoGrid(){},ResizeObserver:class{observe(){}},
 location:{protocol:'http:',hash:'',assign(){}},window:{addEventListener(){}},
 IntersectionObserver:class{observe(){}unobserve(){}disconnect(){}},
 fetch:async(url,options)=>{requests.push({url,options});return {...reply,json:async()=>reply.data,text:async()=>JSON.stringify(reply.data)}}
});
vm.runInContext(client,context);
(async()=>{
 vm.runInContext("csrf='session-csrf'",context);
 await vm.runInContext("persistPhoto(photos[0],'favorite',true)",context);
 assert.equal(requests[0].url,'/api/v1/photos/photo/favorite');
 assert.equal(requests[0].options.credentials,'include');
 assert.equal(requests[0].options.headers.get('x-csrf-token'),'session-csrf');
 assert.equal(requests[0].options.headers.get('if-match'),'"4"');
 assert.equal(photos[0].favorite,true);assert.equal(photos[0].revision,5);
 // A rejected write cannot turn a confirmed favorite off.
 reply={ok:false,status:412,data:{error:{code:'revision_changed'}}};
 vm.runInContext('loadLibrary=async()=>{}',context);
 await vm.runInContext("persistPhoto(photos[0],'favorite',false)",context);
 assert.equal(photos[0].favorite,true);assert.equal(photos[0].revision,5);
 reply={ok:true,status:200,data:{}};
 await vm.runInContext("photoApi('/uploads/test/content',{method:'PATCH',body:new ArrayBuffer(3)})",context);
 assert(requests.at(-1).options.body instanceof ArrayBuffer);
 assert.equal(requests.at(-1).options.headers.has('authorization'),false);
 assert(!html.includes("const photos = [\n      {"));
 assert(html.includes("'/spaces/'+photoSpace+'/nodes'"));
 let tries=0;context.fetch=async()=>{tries++;return tries===1?{ok:false,status:502,text:async()=>'<html>Bad gateway</html>'}:{ok:true,status:200,text:async()=>JSON.stringify({id:'recovered'})}};
 assert.equal((await vm.runInContext("photoApi('/uploads',{method:'POST',body:{name:'retry.png'}})",context)).id,'recovered');assert.equal(tries,2);
 const uploaded=[],notifications=[];context.recordUpload=name=>uploaded.push(name);context.notify=text=>notifications.push(text);vm.runInContext("photoSpace='space';uploadPhoto=async file=>{if(file.name==='bad.png')throw Error('Conexión interrumpida');recordUpload(file.name)};loadLibrary=async()=>{}",context);
 await vm.runInContext("importFiles([{name:'first.png',type:'image/png',size:3},{name:'bad.png',type:'image/png',size:3},{name:'last.png',type:'image/png',size:3}])",context);
 assert.deepEqual(uploaded,['first.png','last.png']);assert(notifications.at(-1).includes('bad.png: Conexión interrumpida'));assert.equal(vm.runInContext('photoBusy',context),false);
 console.log('PASS Photos credentials, CSRF, revisions, binary body and confirmed state.');
})().catch(error=>{console.error(error);process.exitCode=1});
