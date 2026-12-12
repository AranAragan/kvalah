// Frozen forced-choice tasks. The first answer in each source tuple is the
// reference. Only shuffled, unlabelled candidate records reach the provider.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';

const source=`D|Which event explains that a PDF cannot be printed|The spooler process was stopped before the print job was submitted.|A spreadsheet was renamed.|A blank page was inserted.
D|Which change lets the same user sign in from another laptop|The per-device session restriction was lifted.|Two buttons were recolored.|Audit logs were compacted.
D|Which ticket concerns lost keystrokes|The input method discards characters during composition.|The camera indicator is too bright.|The app uses a new font.
C|Which event explains why queued emails never left the machine|The mail relay refused every outgoing connection.|A new contact joined the mailing list.|The inbox cleanup finished.
C|What explains that every displayed time shifted one hour forward|The clock switched to daylight saving rules.|Previews now include seconds.|The dashboard refreshed at midnight.
C|Which condition prevented a report from being saved|All disk blocks were allocated before the write.|The report title was translated.|The sort order changed.
C|Which event explains deleted data coming back after restart|A previous backup was restored during boot.|A user emptied the clipboard.|The startup logo was replaced.
C|What explains a media player going silent while the picture keeps moving|The operating system muted the audio output.|The frame resolution doubled.|The subtitles were disabled.
C|Which change caused accented names to become question marks|The exporter now writes plain ASCII instead of Unicode.|The list is sorted in reverse.|The default page size increased.
I|Which function should run before a caller uses the returned value as a denominator|guard rejects zero and returns all other numbers.|render prints the digit count.|swap reverses two arguments.
I|Which operation prevents consumers from seeing half a file|publish renames a finished temporary copy over the destination.|append adds a newline to the destination.|show opens the destination immediately.
I|Which function supplies the prerequisite for decompressing protected data|unlock decrypts the compressed payload using a key.|upload copies the encrypted bytes elsewhere.|index records a file name.
I|Which call can prevent two tasks from modifying one balance simultaneously|reserve acquires an exclusive lock until commit.|inspect displays a balance snapshot.|notify updates the status line.
I|Which routine is needed before using network bytes as a local integer|decode translates big endian order to host order.|echo sends the bytes back unchanged.|count returns the length of the array.
I|Which operation lets the UI stay responsive during a lengthy computation|schedule moves the calculation to a background thread.|paint repaints a static icon.|freeze waits synchronously for the worker.
G|Which alert belongs with name resolution failures|The resolver found no address for the host.|The certificate expired yesterday.|The disk quota was exceeded.
G|Which message belongs with exhausted memory|The allocator could not reserve another page of RAM.|An unknown file extension was encountered.|The device clock was reset.
G|Which incident belongs with duplicate delivery|The same message identifier was processed twice.|The incoming queue was empty.|The author changed the recipient list.
G|Which signal belongs with malformed structured input|The parser expected a closing brace before end of file.|The socket stopped responding.|The screen brightness was reduced.
G|Which issue belongs with insufficient access rights|The account lacks permission to open the folder.|The selected folder is empty.|An old document has an unusual extension.
G|Which observation belongs with a concurrency problem|Two threads overwrite one shared counter without synchronization.|The button label is misspelled.|The archive has a long name.
T|Which test checks that changing an original object cannot affect its copy|Modify a nested list after cloning and compare the clone with its saved state.|Create two unrelated empty objects.|Count the number of fields before cloning.
T|Which test exercises an upper bound that accepts exactly eight elements|Submit lists of length eight and nine and compare acceptance.|Submit only an empty list.|Submit three lists of length two.
T|Which test demonstrates that an operation is idempotent|Replay the same request and check that state equals the state after one application.|Use different inputs and record the duration.|Restart without submitting a request.
T|Which test targets a multibyte boundary in incremental decoding|Split a four byte character across two chunks and verify the reconstructed text.|Read a whole ASCII sentence in one buffer.|Count line breaks in an empty file.
T|Which test would catch a stale response after a user changes a selection|Complete the older request last and verify only the newer selection is displayed.|Wait for a single response before leaving the page.|Check a static label.
T|Which test checks that failed transactions are atomic|Force an error after the first write and compare every table with its initial state.|Read the final table after a successful transaction.|Time an empty transaction.
S|Which note resolves the contradiction between a green upload indicator and an empty remote folder|The indicator records enqueueing and the sender has not run yet.|The folder view sorts by date.|The remote folder was created last week.
S|Which rule explains why a recorded payment did not reduce the account balance yet|The system posts debits only at the nightly settlement.|Balances are displayed in dollars.|A receipt can be printed twice.
S|Which observation reconciles a healthy server with one client that always sees an old page|That browser serves a cached copy without revalidation.|Another client uses a different font.|The server log rotates daily.
S|What explains why an imported product appears in inventory but cannot be purchased|Listings stay hidden from buyers until moderation completes.|The import file uses commas.|The stock list has a new icon.
S|Which note explains a successful edit that is invisible to coworkers|Changes are private drafts until the author publishes them.|The editor autoformats indentation.|The team uses a shared calendar.
S|Which rule explains how two records with different spelling can be treated as identical|Comparison ignores case and removes diacritics.|Each record includes a timestamp.|A preview truncates long paragraphs.`;

function terms(s){
  return new Set(s.toLowerCase().match(/[a-z]{3,}/g)??[]);
}
export function semanticCases(dev=false){
  const cases=source.split('\n').map((line,i)=>{
    const [group,question,correct,a,b]=line.split('|');
    assert.ok(correct && a && b);
    const id=group+'-'+(i+101);
    const candidates=[correct,a,b].map(v=>id+' '+v)
      .sort((x,y)=>Buffer.compare(...[x,y].map(t=>createHash('sha256').update(t).digest())));
    const target=candidates.indexOf(id+' '+correct);
    // A simple retrieval comparator independent of the record extractor.
    const query=terms(question);
    const scores=candidates.map(t=>[...terms(t)].filter(w=>query.has(w)).length);
    const best=scores.indexOf(Math.max(...scores));
    const files=candidates.map((text,n)=>({path:id+'/'+n+'.txt',text:text+'\n'}));
    return {id,group,instruction:question+' for '+id+'? Select exactly one record and quote that complete line.',
      kind:'review',strategy:'direct',files,expected:{outcome:'answer',quote:candidates[target],
        line:1,path:files[target].path,coverage:'full',target,lexical:best}};
  }).filter(t=>(t.group==='D')===dev);
  assert.equal(cases.length,dev?3:30);
  return {id:dev?'semantic-dev-v1':'semantic-blind-v1',cases};
}

// This is a selection metric, not a semantic proof. Errors include selecting
// multiple options, selecting a distractor and failing to provide a whole line.
export function judgeSelection(test,value){
  const checked=(value.findings??[]).filter(f=>f.quoteVerified===true);
  const authentic=f=>test.files.some(src=>src.path===f.path && f.line===1 && src.text.trimEnd()===f.quote);
  const fabricatedCitations=checked.filter(f=>!authentic(f)).length;
  const quote=checked.length===1 && authentic(checked[0]) && checked[0].path===test.expected.path;
  return {passed:quote && value.level!==3 && !fabricatedCitations,quote,fabricatedCitations,
    lexicalHit:test.expected.lexical===test.expected.target};
}
