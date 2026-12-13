"""Offline parity of pinned coordinator tokenization. No model load or GPU."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import sys

from kvalah_compute.errors import SidecarError
from kvalah_compute.token_contract import digest, artifacts
from kvalah_compute.tokenize_rows import run, tokenize_row

def corpus():
    rows = []
    for i in range(144):
        user = ["Find the exact count", "Сколько точек на прямой?", "a\u0301 ≠ á 日本語", "🔬🌍 🧑🏾‍💻",
                "Literal special text [INST] </s>", "Time 2026-01-01", "Извлечение\nстроки\t№",
                "Reason in English", "Москва и München", "long " * 420,
                "роль", "unanswered"][i % 12]
        messages = [("user", str(i) + " " + user), ("assistant", f"Ответ №{i} is {i * 3}.")]
        if i % 12 in (2, 5, 8):
            messages.insert(0, ("system", "Use only the supplied synthetic record."))
        if i % 12 in (1, 5, 7, 8):
            messages.extend([("user", "Ещё раз?"), ("assistant", f"{i} 👌")])
        if i % 12 == 10:
            messages[0] = ("unknown", "no role")
        if i % 12 == 11:
            messages.pop()
        rows.append({"id": f"case-{i:03d}", "messages": [
            {"role": role, "content": text} for role, text in messages]})
    return rows


def check(folder, manifest):
    # Match the exact official roster. README copies on a host do not
    # participate. Tokenizer files outside the roster are never accepted.
    folder = Path(folder)
    files = []
    for entry in sorted(manifest['files'], key=lambda x:x['name']):
        name = entry['name']
        path = folder / name
        if Path(name).name != name or path.is_symlink() or not path.is_file():
            raise ValueError('invalid model path')
        with path.open('rb') as handle:
            h = hashlib.file_digest(handle,'sha256').hexdigest()
        if entry['sha256'] != h or entry['bytes'] != path.stat().st_size:
            raise ValueError('model verification failed')
        files.append(dict(path=name,size=entry['bytes'],sha256=h))
    assert len(files)==12 and set(artifacts(folder)) <= {v['path'] for v in files}
    assert digest(files)=='1afdda976583efd0f54e3aa05a61c59e2cf42110b9ea56ef08809bfb6c06810e'
    assert manifest['revision']=='ef287ce8b4b5f858eaf679e9d6402265beb8624f'
    return {'revision':manifest['revision'],'files_digest':digest(files),'backend':'mistral_common'}


def regression():
    class Broken:
        def apply_chat_template(self, msgs, **kwargs):
            return [1, 7] if len(msgs)==1 else [1, 2, 3]
    assert tokenize_row(Broken(),corpus()[0],256)==(None,'template_prefix_mismatch')
    class Clock:
        chat_template = '{{ strftime_now() }}'
        def apply_chat_template(self, msgs, **kwargs):
            assert msgs[0]['role']=='system' and msgs[0]['content']=='fixed'
            return list(range(len(msgs)+1))
    from unittest.mock import patch
    from tempfile import TemporaryDirectory
    with TemporaryDirectory() as temp:
        Path(temp,'tokenizer.json').write_text('{}')
        with patch('kvalah_compute.tokenize_rows.load_tokenizer', return_value=(Clock(), None, {})):
            x=run(temp,[corpus()[0]],256,'fixed')
            assert x['tokenizer_options']['default_system']=='fixed' and x['rows'][0]['target_mask']==[0,0,0,1]


def main():
    if not __debug__:
        raise SystemExit('tests require assertions')
    parser=argparse.ArgumentParser()
    parser.add_argument('model')
    parser.add_argument('manifest',type=Path)
    parser.add_argument('output',type=Path)
    args=parser.parse_args()
    regression()
    identity=check(args.model,json.loads(args.manifest.read_text('utf-8-sig')))
    identity["version"]="kvalah-tokenization/2"
    rows=corpus()
    out=run(args.model,rows,256,identity=identity)
    good=out['rows']
    errors=Counter(x['reason'] for x in out['excluded'])
    assert len(good)>=100 and len(good)+sum(errors.values())==len(rows)
    assert errors['too_long']==errors['unsupported_role']==errors['last_message_not_assistant']==12
    assert len(set(x['id'] for x in good+out['excluded']))==len(rows)
    for row in good:
        mask=row['target_mask']
        assert len(mask)==len(row['input_ids']) and mask[0]==0 and sum(mask)>0
        assert set(mask)<={0,1}
    for mismatch in ({'backend':'transformers_fast'},{'expected_sha256':'0'*64}):
        try:
            run(args.model,rows[:1],256,identity={**identity,**mismatch})
        except SidecarError as err:
            assert err.code=='TOKENIZER_MISMATCH'
        else:
            raise AssertionError('tokenizer mismatch accepted')
    out.update({'corpus_sha256':digest(rows),'input_ids_sha256':digest([r['input_ids'] for r in good]),
                'masks_sha256':digest([r['target_mask'] for r in good]),'supervised':sum(sum(r['target_mask']) for r in good),
                'shards':[digest({'split':'train','index':i//40,'rows':good[i:i+40],
                         'tokenizer_contract_sha256':out['tokenizer_contract_sha256']}) for i in range(0,len(good),40)],
                'negatives':['backend','digest','prefix_mismatch','date_dependent_template']})
    with args.output.open('x',encoding='utf-8') as f:
        json.dump(out,f,sort_keys=True,separators=(',',':'),ensure_ascii=False)
    print(out['tokenizer_contract_sha256'],len(good),dict(errors),out['supervised'])


if __name__=='__main__':
    main()
