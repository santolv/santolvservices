// Run the actual shared client with each service page's identity.
const fs=require('node:fs'),vm=require('node:vm'),assert=require('node:assert/strict'),path=require('node:path');
const script=fs.readFileSync(path.join(__dirname,'../../frontend/shared/records.js'),'utf8');
async function check(service){
 const html=fs.readFileSync(path.join(__dirname,`../../frontend/${service}/index.html`),'utf8');
 assert(html.includes(`data-service="${service}"`));
 const elements=new Map(),requests=[];
 const frontend=path.join(__dirname,'../../frontend',service);
 assert(!html.includes('record-tabs'));assert(!html.includes(service==='notes'?'id="task-fields"':'id="note-fields"'));
 const ids=new Set([...html.matchAll(/\bid="([^"]+)"/g)].map(m=>m[1]));
 function element(id){if(!ids.has(id))throw Error('Controller requested another screen element: '+id);if(!elements.has(id))elements.set(id,{hidden:false,disabled:false,value:'',checked:false,textContent:'',children:[],dataset:{},elements:{},addEventListener(){},setAttribute(){},replaceChildren(){},append(){},reset(){},focus(){}});return elements.get(id)}
 if(service==='tasks') {
  for(const key of ['q','archived','status','priority'])element('filters').elements[key]={value:key==='archived'?'false':'',addEventListener(){}};
  element('edit-form').elements.note_id={value:'',options:[]};
 }
 const context=vm.createContext({console,URLSearchParams,AbortController,Intl,Date,encodeURIComponent,location:{protocol:'http:',search:'',replace(){throw Error('Unexpected redirect')}},window:{addEventListener(){},SantolvShell:{account(){},session(){}}},document:{body:{dataset:{service}},getElementById:element,addEventListener(){},createElement(){return{}},querySelectorAll(){return[]}},fetch:async(url)=>{requests.push(url);return {ok:true,status:200,json:async()=>url.endsWith('/me')?{csrf_token:'test',expires_at:'2099-01-01T00:00:00Z'}:{items:[],next_cursor:null}}}});
 vm.runInContext(script,context);
 if(service==='notes') {
  for(const file of ['markdown.js','editor.js'])vm.runInContext(fs.readFileSync(path.join(frontend,file),'utf8'),context);
 } else vm.runInContext(html.match(/<script>([\s\S]*?)<\/script>/)[1],context);
 await new Promise(resolve=>setImmediate(resolve));
 assert(requests.some(url=>url.includes('/api/v1/'+service+'?')));
 assert(!requests.some(url=>url.includes('notes-tasks')));
 if(service==='tasks') {
  assert.equal(element('new').textContent,'Nueva tarea');
  assert(html.includes('id="archived-filter" hidden'));
  assert.equal(element('message').textContent,'No hay resultados.');
 } else {
  assert(requests.some(url=>url.includes('summary=true')));
  assert.equal(element('new').disabled,false);
  assert.equal(element('save-state').textContent,'');
  require(path.join(frontend,'markdown.test.cjs'));
 }
}
(async()=>{await check('notes');await check('tasks');console.log('PASS Notas y Tareas cargan su API independiente y sus filtros propios.');})().catch(error=>{console.error(error);process.exitCode=1});
