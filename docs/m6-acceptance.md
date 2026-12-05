# M6 楠屾敹璁板綍锛氬彲鍒嗗彂瀹㈡埛绔?
- 鏃ユ湡锛?026-12-05
- 鑼冨洿锛歁6 spec锛坄docs/superpowers/specs/2026-12-05-reachly-client-design.md`锛壜?2.2 鐨?11 鏉℃墜宸ラ獙鏀?+ 搂12.3 鐨勪笁鏉′氦浠樺懡浠?- 缁撹鍏堣锛?*11 鏉￠噷 4 鏉″畬鍏ㄨ瘉瀹烇紙1銆?銆?銆?锛夛紝7 鏉￠儴鍒嗚瘉瀹烇紙3銆?銆?銆?銆?銆?0銆?1锛夛紝娌℃湁涓€鏉″畬鍏ㄦ病纰?*銆傞儴鍒嗚瘉瀹炵殑閮藉啓娓呬簡銆屽仛鍒板摢涓€姝ャ€佸摢涓€姝ユ病鍋氥€嶏紱鏈鐩栭」闆嗕腑鍦?搂5銆?- 璇佹嵁閮借惤鍦?`docs/m6-evidence/`锛坄task-NN-*.log` / `*.ps1`锛夛紝鏈枃浠跺彧鎽樺綍鍏抽敭琛屻€?- **瀵嗙爜澶勭悊**锛氭墍鏈?*杩愯鏃剁敓鎴?*鐨勪复鏃跺瘑鐮侊紙鎺㈤拡閲岀殑 `PASSWORD1/2/3`銆佸啋鐑熼噷鐨?`--password <鍊?`锛夊湪鏈枃妗ｄ笌 `.superpowers/` 淇濈暀鐨勮浆褰曞壇鏈噷閮藉凡鏇挎崲涓?`REDACTED`锛涗复鏃舵暟鎹洰褰曚篃宸叉暣鐩綍鍒犻櫎銆傝浆褰曢噷鍓╀笅鐨?`12345678` / `73912054` / `11111111` 涔嬬被鐨?8 浣嶆暟瀛楁槸瑙勮寖 搂6.1 涓庡崟娴?鎺㈤拡閲岀殑**绀轰緥鍊兼垨澶瑰叿**锛堜緥濡?搂2.4 閭ｄ釜涓€娆℃€ф浛韬?agent 鐨勫浐瀹氬瘑鐮侊級锛屼笉鏄换浣曚竴娆＄湡瀹炰細璇濈殑瀵嗙爜銆傛渶缁堜慨澶嶆柊澧炵殑涓ゅ紶鎺㈤拡鎴浘锛坄fix2-*.png`锛屾湭鎻愪氦锛夐噷鑳界湅鍒版帰閽?*鑷繁閭ｅ彴琚帶寮曟搸**鐨勪复鏃跺瘑鐮侊細璇ュ紩鎿庡湪鎺㈤拡缁撴潫鏃惰寮烘潃銆佷复鏃舵暟鎹洰褰曞凡鍒犻櫎锛屽瘑鐮侀殢涔嬪け鏁堬紱鏂囨。姝ｆ枃涓嶅杩拌繖浜涘€笺€?
---

## 1. 鐜

| 椤?| 鍊?|
|---|---|
| 鏃ユ湡 | 2026-12-05锛堟墦鍖?瀹夎/鎺㈤拡锛歍ask 13/14/15锛涗笁鏉′氦浠樺懡浠や簬 20:23 璧峰璺戯級 |
| 鏈哄櫒 | 鍗曞彴寮€鍙戞満锛欼ntel Core i5-14400F锛?1.8 GB RAM锛屾樉绀洪€傞厤鍣?`GameViewer Virtual Display Adapter`锛?*娌℃湁绗簩鍙版満鍣?*锛?|
| Windows | Microsoft Windows 11 涓撲笟鐗堬紝10.0.26300锛孊uild 26300锛?*娌℃湁 `pwsh`锛?锛?*锛宍pwsh` 瑙ｆ瀽鍒?Windows PowerShell 5.1 |
| 鏋勫缓鍛戒护 | `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"; powershell -NoProfile -File scripts/package.ps1 -Version 0.1.0`锛堝唴閮ㄥ彧璺?`cargo build --release -p reachly-client`锛?|
| 浜х墿 | `Reachly.exe` **25,900,762 瀛楄妭锛?4.70 MiB锛?*锛宍FileVersion`/`ProductVersion` = `0.1.0.0`锛宍CompanyName` = `Reachly`锛孭E `Subsystem=2`锛圵indows GUI锛夛紝SHA256 `091D696DFA05899E2F8B16AA2629544383DBB302D4F6E0D63EFEFBBA17D75086` |
| 瀹夎鍖?| `dist/reachly-m6.zip` **8,851,185 瀛楄妭锛?.44 MiB锛?*锛堟渶缁堜骇鐗╁疄娴嬶紝瑙?`task-15-fix-package.log`锛涙洿鏃╁嚑杞殑鍖呭ぇ灏忓湪 8,850,134鈥?,851,053 涔嬮棿娴姩锛屼笉瑕佺敤閭ｄ簺鏁板瓧锛夛紝7 涓潯鐩紱瑙ｅ帇鍗崇敤锛屾棤闇€绠＄悊鍛?|
| 瀹夎浣嶇疆 | `%LOCALAPPDATA%\Programs\Reachly`锛坧er-user锛夛紱鐢ㄦ埛鏁版嵁鍦?`%LOCALAPPDATA%\Reachly` |

> exe 姣?spec 搂10.1 浼扮殑 40鈥?5 MB 灏忥紝鏄洜涓洪偅涓及绠楁潵鑷?debug 鏋勫缓锛?7.8 MB锛夛紱release 鏃犺皟璇曚俊鎭湰鏉ュ氨灏忥紝璧勬簮鍙鍔?364 KB锛坄task-14-report.md` 搂2.3锛夈€?
---

## 2. 閫愭潯楠屾敹

| # | 楠屾敹椤?| 缁撹 | 涓€鍙ヨ瘽璇佹嵁 |
|---|---|---|---|
| 1 | 骞插噣瀹夎 鈫?寮€濮嬭彍鍗?鈫?鍙屽嚮 鈫?涓枃鐣岄潰銆佹棤榛戠獥鍙?| **璇佸疄** | `INSTALL_EXIT=0 FILES=5 STARTLNK=True`锛涘惎鍔ㄥ悗鍙湁涓€涓澹崇獥鍙?+ 涓€涓?`--engine agent` 瀛愯繘绋?|
| 2 | 閲嶅惎 ID 涓嶅彉銆佸瘑鐮佸彉鍖栵紱鍋滄鍐嶅紑鍚?ID 涓嶅彉銆佸瘑鐮佸彉鍖?| **璇佸疄** | `first=546618032 second=546618032`锛沗PASSWORD1/2/3` 涓夋浜掍笉鐩稿悓 |
| 3 | 涓ゅ彴鏈哄櫒杩為€?| **閮ㄥ垎璇佸疄** | 鍗曟満鏇胯韩锛氬澹?+ 鏈満淇′护 + CLI 鎺х锛岀湡瀹炰細璇?`sess-1` 寤烘垚锛?*璺ㄥ叕缃戞湭澶嶆祴**锛屼笖**杈撳叆娉ㄥ叆/鍓创鏉垮唴瀹?鍋滄鍚庡绔洖 idle 閮芥病瀹為檯楠岃瘉** |
| 4 | 瀵嗙爜閿欒 鈫?鐣岄潰銆屽瘑鐮佷笉瀵光€︺€嶏紝琚帶绔户缁瓑寰?| **閮ㄥ垎璇佸疄** | 寮曟搸渚т笌鏂囨鍗曟祴閮芥湁锛涘澹充笂杩欏彞浼氳 `internal` 瑕嗙洊锛堣 搂3锛?|
| 5 | 鍛戒护琛屾棤瀵嗙爜锛沗--password-stdin` | **璇佸疄** | `AGENT_CMDLINE` 閲屾病鏈夊瘑鐮侊紝鎺х寮曟搸鍙湁 `--password-stdin` |
| 6 | 寮曟搸宕╂簝鎭㈠ 鈫掋€屽嚭閿欎簡锛氣€︺€? 閲嶈瘯鍙敤 | **閮ㄥ垎璇佸疄** | 9 涓敊璇爜鏂囨鐢卞崟娴嬮拤浣忥紱**娌℃湁鐢ㄤ换鍔＄鐞嗗櫒寮烘潃寮曟搸鍐嶇‘璁ょ晫闈?* |
| 7 | 骞跺彂瑙勫垯涓夋潯 | **閮ㄥ垎璇佸疄** | 绗?2 鏉＄鍒扮璇佸疄锛涚 1銆? 鏉′互鍗曟祴涓轰富 |
| 8 | 澶栧３琚己鏉€ 鈫?寮曟搸 鈮? s 鑷閫€鍑猴紱鏃犵浜屽疄渚?| **閮ㄥ垎璇佸疄** | EOF 鍐掔儫 + 鍗曞疄渚嬫帰閽堣瘉瀹烇紱**寮烘潃澶栧３鏈洿鎺ュ娴?* |
| 9 | 鍗歌浇锛氬揩鎹锋柟寮?Run/瀹夎鐩綍娑堝け锛岀敤鎴锋暟鎹繚鐣欏苟鎵撳嵃 | **璇佸疄** | `task-15-final-uninstall.log` 閫愯鍒犻櫎璁板綍 + 鍒犻櫎鍚庡鏌ュ叏 False |
| 10 | 闅愮锛氭柇缃戝彲鐢ㄣ€乶etstat 鍙淇′护/TURN銆佹棩蹇楁棤鏄庢枃瀵嗙爜 | **閮ㄥ垎璇佸疄** | `--events` 妯″紡 stderr 瀵嗙爜鍖归厤 0锛?*鏈姄鍖呫€佹湭鐪熺殑鏂綉銆佹湭鍏ㄩ噺 grep 鏃ュ織鐩綍** |
| 11 | 閫€鍑哄畨鍏細纭妗嗐€佹棤娈嬬暀寮曟搸銆併€屽鏂规病鏈夋寜浣忕殑閿€?| **閮ㄥ垎璇佸疄** | 纭妗嗕笌鏃犳畫鐣欏紩鎿庤瘉瀹烇紱鎸変綇鐨勯敭**鏈洿鎺ラ獙璇?*锛堥渶瑕佺湡瀹炲绔級 |

### 2.1 骞插噣瀹夎 鈫?寮€濮嬭彍鍗?鈫?鍙屽嚮 鈫?涓枃鐣岄潰銆佹棤榛戠獥鍙ｏ紙**璇佸疄**锛?
**鍛戒护**锛坄task-15-final-cycle.log`锛夛細

```powershell
# 鍓嶇疆锛欴EST / DATA / 蹇嵎鏂瑰紡 / 娉ㄥ唽琛ㄩ」 / Reachly 杩涚▼ 鍏ㄩ儴涓?False/0锛堝共鍑€瀹夎浣嶏級
Start-Process "dist\reachly-m6\瀹夎.cmd" -ArgumentList "-DesktopShortcut","-Quiet" -Wait
Start-Process "$env:LOCALAPPDATA\Programs\Reachly\Reachly.exe" -WorkingDirectory "$env:LOCALAPPDATA\Programs\Reachly"
```

**棰勬湡**锛氬畨瑁呮垚鍔熴€佸紑濮嬭彍鍗曞嚭鐜板浘鏍囥€佸弻鍑诲悗鏄腑鏂囩晫闈笖娌℃湁鎺у埗鍙扮獥鍙ｃ€?
**瀹為檯**锛?
```text
INSTALL_EXIT=0 FILES=5 EXE_MATCH=True
STARTLNK=True DESKTOPLNK=True KEY=True
KEY_VALUES DisplayName=[Reachly 杩滅▼鍗忓姪] Version=[0.1.0] Publisher=[Reachly]
           UninstallString=["...\Programs\Reachly\鍗歌浇.cmd"] NoModify=1 NoRepair=1
INSTALL_DID_NOT_WRITE_RUN=True
LAUNCH_SHELL_PID=5332 TITLE=[Reachly] ENGINE_PID=21244
```

- 蹇嵎鏂瑰紡灞炴€э細`TargetPath`銆乣WorkingDirectory`銆乣IconLocation`銆乣Description=Reachly 杩滅▼鍗忓姪` 鍏ㄩ儴姝ｇ‘锛坄task-15-report.md` 搂3.3锛夈€?- 鏃犻粦绐楀彛锛歅E `Subsystem=2`锛坄task-14-report.md` 搂2.3锛夛紝鍚姩鍚庡彧鏈夊澹崇獥鍙?+ 涓€涓?`--engine agent` 瀛愯繘绋嬶紝娌℃湁鎺у埗鍙帮紙`task-15-final-launch.log`锛夈€?- 涓枃鐣岄潰锛氭埅鍥?`task-11-shell-window.png`锛堥娆＄粯鍒讹級涓?`task-14-shell-themed.png`锛堝祵鍏ユ竻鍗曞悗锛屽師鐢熸帶浠跺凡涓婚鍖栵級銆?
**缁撹**锛?*璇佸疄**銆傞檺瀹氭潯浠讹細鎵€璋撱€屽共鍑€銆嶆槸**瀹夎浣?*骞插噣锛堝畨瑁呯洰褰?鐢ㄦ埛鏁版嵁/蹇嵎鏂瑰紡/娉ㄥ唽琛ㄩ」鍏ㄤ笉瀛樺湪锛夛紝涓嶆槸鍏ㄦ柊 Windows 闀滃儚锛涘悓涓€鍙版満鍣ㄤ笂鍋氳繃 Task 11/13/14 鐨勭紪璇戜笌鎺㈤拡銆?鍙﹀ `INSTALL_DID_NOT_CREATE_DATA=False` 鍙嚭鐜板湪鏈€缁堣繖涓€杞細璇ヨ疆鐨勩€屽惎鍔ㄣ€嶆楠ゅ湪瀹夎涔嬪悗璺戣繃锛岀▼搴忚嚜宸卞垱寤轰簡 `%LOCALAPPDATA%\Reachly`锛涘崟鐙獙璇佸畨瑁呭櫒鏃惰鍊兼槸 `True`锛坄task-15-report.md` 搂3.3锛夈€?
### 2.2 閲嶅惎 ID 涓嶅彉銆佸瘑鐮佸彉鍖栵紱鍋滄鍐嶅紑鍚?ID 涓嶅彉銆佸瘑鐮佸彉鍖栵紙**璇佸疄**锛?
**鍛戒护**锛歚task-13-startup-probe.ps1`锛堣捣涓€娆°€佽绐楀彛閲岀殑 9 浣?ID銆佸叧绐椼€佸啀璧蜂竴娆°€佸啀璇伙級涓?`task-13-probe.ps1`锛堢偣銆屽仠姝㈣鎺с€嶁啋銆屽紑鍚鎺с€嶏紝浠庡壀璐存澘鍙栧瘑鐮侊級銆?
**棰勬湡**锛氬悓涓€娆℃帰閽堥噷锛孖D 涓ゆ鐩稿悓锛涙瘡娆¤鎺у紩鎿庨噸鍚兘鎹㈡柊瀵嗙爜銆?
**瀹為檯**锛?
```text
PASS  first launch shows a 9-digit ID  id=546618032
PASS  device ID survives a restart  first=546618032 second=546618032
PASS  copy password puts 8 digits on the clipboard
DEVICE_ID='215712570' PASSWORD1='REDACTED'        # 8 浣嶏紱鏃ュ織閲岀殑鍊煎凡鏀瑰啓
PASS  stop button stops the agent engine (<= 7 s)
PASSWORD2='REDACTED'                              # 鈮?PASSWORD1
PASS  restart issues a new password
```

涓夋瀵嗙爜涓や袱涓嶅悓锛孖D 鍏ㄧ▼涓嶅彉銆?
- **涓や釜鎺㈤拡鐢ㄧ殑鏄袱涓笉鍚岀殑涓存椂韬唤鐩綍**锛欼D 绋冲畾鏄湪**姣忎釜涓存椂 `LOCALAPPDATA` 鍐呴儴**楠岃瘉鐨勶紙startup 鎺㈤拡 `reachly-task13b-鈥 鎶?`546618032`锛屼富鎺㈤拡 `reachly-task13-鈥 鎶?`215712570`锛夈€備袱涓洰褰曞悇鏈変竴浠芥柊鐢熸垚鐨?`identity.key`锛屾墍浠ヤ袱涓紪鍙蜂笉鍚屾槸棰勬湡鐨勶紝涓嶆槸銆孖D 鍙樹簡銆嶃€?- 涓绘帰閽堥噷杩樻湁绗笁娆″瘑鐮侊紙`PASSWORD3`锛夛紝鏉ヨ嚜**鍑虹珯杩炴帴澶辫触鍚庤嚜鍔ㄦ仮澶嶈鎺у紩鎿?*鈥斺€旈偅灞炰簬绗?7 鏉＄殑骞跺彂瑙勫垯锛屼笉鎷挎潵褰撴湰鏉¤瘉鎹紝鍙綔銆屽紩鎿庨噸寤?鈬?鎹㈠瘑鐮併€嶇殑鏃佽瘉銆?- **闅愮澶勭悊**锛氭帰閽堢敓鎴愮殑涓夋涓存椂瀵嗙爜宸蹭粠鏈枃浠朵笌鎴戞柟淇濈暀鐨勬帰閽堟棩蹇楅噷鏀瑰啓涓?`REDACTED`锛涘畠浠殢寮曟搸閫€鍑烘湰灏卞け鏁堬紝鍐嶅姞涓婄湅涓嶅埌鍊硷紝绛変簬褰诲簳浣滃簾銆?
**缁撹**锛?*璇佸疄**銆?
### 2.3 涓ゅ彴鏈哄櫒杩為€氾紙**閮ㄥ垎璇佸疄**锛?
鍙仛浜?*鍗曟満鏇胯韩**锛氬澹筹紙琚帶锛? 鏈満淇′护鏈嶅姟锛坄reachly-signaling-server.exe`锛宍127.0.0.1:8080`锛? CLI 鎺х锛堜繚鐣欑殑 `reachly-controller.exe`锛夈€?
**棰勬湡**锛氭帶绔兘缁忎俊浠や笌鏈嶅姟绔崗鍟嗗嚭濯掍綋浼氳瘽锛岀敾闈㈢绾胯捣鏉ワ紱杩欐槸銆屼袱鍙版満鍣ㄣ€嶇殑鏈€灏忓彲鏇夸唬楠岃瘉銆?
**鍛戒护**锛?
```powershell
.\target\debug\reachly-signaling-server.exe            # 127.0.0.1:8080
.\target\debug\Reachly.exe                             # 澶栧３锛宑onfig.ini 鎸囧悜 ws://127.0.0.1:8080/ws
.\target\debug\reachly-controller.exe --url ws://127.0.0.1:8080/ws --target <澶栧３ ID> --password <澶栧３瀵嗙爜>
```

**瀹為檯**锛?
```text
PASS  controller CLI reaches media_ready (video window)  hwnd=4591066 exited=False
AGENT_LOG_TAIL=... INFO agent encoder ready ... encoder="AMDh264Encoder" backend="hardware"; 
               INFO clipboard sync started session_id=sess-1; INFO input bridge started session_id=sess-1
PASS  agent log mentions the controller session  len=2742
PASS  controller CLI exits after closing its window
PASS  agent survives the controller leaving
```

鍗筹細**鐪熷疄鐨?WebRTC 浼氳瘽 `sess-1` 寤虹珛鎴愬姛**锛岀敾闈㈢紪鐮佸櫒璧锋潵锛圓MD 纭紪锛夈€佽緭鍏ユˉ涓庡壀璐存澘鍚屾鍚姩锛屾帶绔獥鍙ｆ嬁鍒拌棰戣建鍚庡叧闂€佽鎺х涓嶅穿銆?
**娌℃湁鍋氬埌鐨勶紙杩欐潯鍙瘉鏄庛€屼細璇濊兘寤虹珛銆嶏紝涓嶈瘉鏄庛€岃繙绋嬫搷浣滆兘鐢ㄣ€嶏級**锛?1. **鐪熷疄涓ゅ彴鏈哄櫒璺ㄥ叕缃戞湭澶嶆祴**鈥斺€擬5 鐨勮法鍏綉楠屾敹锛坄docs/m5-acceptance.md`锛夎鐩栫殑鏄袱涓?CLI bin锛汳6 鐨勫澹冲彧鍦ㄦ湰鏈轰俊浠や笅楠岃瘉杩囷紝璺ㄥ叕缃戞墦娲炰笌 TURN 涓户瀵?M6 瀹㈡埛绔悓鏍锋湭楠屻€?2. **杈撳叆娉ㄥ叆娌℃湁瀹為檯鐢熸晥楠岃瘉**锛歚input bridge started` 鍙瘉鏄庢ˉ绾跨▼璧锋潵浜嗭紱鏈娌℃湁鎶婇紶鏍?閿洏浜嬩欢娉ㄨ繘瀵圭骞惰瀵熸闈㈠搷搴旓紙閭ｉ渶瑕?m3 鐨?`--test-input` 鎴栫湡瀹炲绔級銆?3. **鍓创鏉垮唴瀹规病鏈夊疄闄呴€佽揪楠岃瘉**锛歚clipboard sync started` 鍙槸 worker 鍚姩锛涙病鏈夊湪涓ょ澶嶅埗鏂囨湰姣斿缁撴灉銆?4. **A 鐐广€屽仠姝㈣鎺с€嶁啋 B 鍥炲埌 idle 鏈獙**锛氭湰娆℃病鏈夊湪琚帶绔細璇濊繘琛屼腑鍋滄浼氳瘽锛涗細璇濇槸鍥犳帶绔叧绐楃粨鏉熺殑銆?
**缁撹**锛?*閮ㄥ垎璇佸疄**銆?
### 2.4 瀵嗙爜閿欒 鈫?鐣岄潰銆屽瘑鐮佷笉瀵光€︺€嶏紝琚帶绔户缁瓑寰咃紙**閮ㄥ垎璇佸疄**锛?
**鍛戒护**锛氭帰閽堝厛鐢ㄤ竴涓?*鐙珛鐨勬浛韬?agent**锛坄reachly-agent.exe`锛屽浐瀹氬瘑鐮?`11111111`锛屾敞鍐屾垚 `id=709580497`锛夊綋琚帶鐩爣锛涚劧鍚庡湪澶栧３閲屽～杩欎釜 ID + 涓€涓?*鏁呮剰閿欑殑**瀵嗙爜锛岀偣銆岃繛鎺ャ€嶃€?
**棰勬湡**锛氱孩瀛楄鏄剧ず `auth` 鏂囨銆屽瘑鐮佷笉瀵广€傝鍚戝鏂圭‘璁ゆ湰娆″紑鍚悗鏄剧ず鐨勯偅 8 浣嶆暟瀛椼€傘€嶏紝涓斾笉鎻愩€岄攣瀹氥€嶏紱琚帶绔粛鍦ㄧ瓑寰呫€佸彲缁х画琚繛銆?
**瀹為檯**锛?
```text
PASS  standalone target agent is registered  id=709580497
PASS  connect button spawns the controller engine  log evidence
PASS  controller engine hits the wrong-password error
CONTROLLER_ENGINE_LOG=... controller connected to signaling target=709580497
   | Reachly: connect/negotiate failed: the agent rejected authentication: password does not match
PASS  shell survives the failed connect
```

- 琚嫆鐨勬槸**鏇胯韩 agent `709580497`**锛堜笉鏄澹宠嚜宸遍偅涓嚜鍔ㄦ殏鍋滅殑 agent锛夛細鏃ュ織閲?`target=709580497` + `the agent rejected authentication` 鏄紩鎿庝晶鐨勭洿鎺ヨ瘉鎹€?- 銆屼笉鎻愰攣瀹氥€嶆湁涓ゆ潯鏀拺锛歚reachly-agent` 鐨勯壌鏉冨け璐ュ彧鍥?`AuthResult{ok:false}`锛屼唬鐮侀噷娌℃湁浠讳綍閿欒璁℃暟/閿佸畾锛圡6 spec 搂9.5 宸插啓鏄庤繖鏄湰鏈熷凡鐭ョ己鍙ｏ級锛涙枃妗堝崟娴?`ui_state::tests::the_auth_copy_does_not_promise_a_lockout`锛堟暣鍙ョ浉绛夛紝涓旀柇瑷€涓嶅惈銆岄攣瀹氥€嶏級銆?- 銆岃鎺х缁х画绛夊緟銆嶅彧鍋氬埌銆屾浛韬?agent 鍦ㄨ鎷掍箣鍓嶆槸娉ㄥ唽鐫€銆佽兘搴旂瓟鐨勩€嶏紱鎺㈤拡**娌℃湁**鍦ㄦ嫆缁濅箣鍚庡啀鎺竴娆″畠鏄惁杩樺湪绛夊緟锛堟浛韬繘绋嬪埌娓呯悊闃舵鎵嶈鏉€锛夈€?
**娌¤兘璇佸疄鐨勯偅涓€鍗?*锛氬澹充笂閭ｅ彞绾㈠瓧鐣欎笉浣忋€俙Model::on_controller_exit(闈?0)` 浼氭妸鎺х鍗＄墖鍥哄畾缃负 `Failed(Internal)`锛坄crates/reachly-client/src/ui_state.rs`锛夛紝鑰屾湰鍦伴壌鏉冨け璐ュ悗寮曟搸绾?100 ms 灏遍€€鍑恒€傛帰閽堝彧鏂█浜?`shell survives the failed connect`锛?*娌℃湁**璇荤孩瀛楄鐨勫唴瀹癸紝鎵€浠ャ€岀晫闈㈡樉绀哄瘑鐮佷笉瀵广€嶈繖鍙ユ槸**浠ｇ爜 + 鍗曟祴鏀拺锛屼笉鏄湰娆″疄娴?*銆傝繖鏄湰閲岀▼纰戝敮涓€涓€澶勩€屾枃妗堝銆佹樉绀洪敊銆嶇殑缂洪櫡锛岃 搂3銆?
**缁撹**锛?*閮ㄥ垎璇佸疄**銆?
### 2.5 鍛戒护琛屾棤瀵嗙爜锛沗--password-stdin`锛?*璇佸疄**锛?
**鍛戒护**锛堟帰閽堢敤鍚屼竴鏉?`Get-CimInstance Win32_Process` 鍙栧懡浠よ锛夛細

```powershell
Get-CimInstance Win32_Process | Where-Object Name -eq 'Reachly.exe' | Select-Object -ExpandProperty CommandLine
```

**棰勬湡**锛氭墍鏈?`Reachly.exe` 杩涚▼锛堝澹?+ 寮曟搸锛夌殑鍛戒护琛岄噷閮芥病鏈?8 浣嶅瘑鐮侊紱鎺х鍙嚭鐜?`--password-stdin`銆?
**瀹為檯**锛?
```text
AGENT_CMDLINE="...\Reachly.exe" --engine agent --url ws://127.0.0.1:8080/ws --fps 30 --bitrate 3000000
  --max-bitrate 3000000 --display 0 --identity ...\Reachly\identity.key --events
PASS  agent argv has --events
PASS  agent argv has --identity
PASS  agent argv has no password
```

鎺х寮曟搸鐨?argv 鍙湁 `--password-stdin`锛坄crates/reachly-client/src/config.rs` 鐨?`controller_args`锛夛紝瀵嗙爜缁?stdin 绗竴琛?`password <8 浣?` 浼犲叆锛涗簰鏂ヤ笌棣栬瑙ｆ瀽鐢?`reachly-controller` 鐨勫崟娴?`password_and_password_stdin_are_mutually_exclusive`銆乣auth_line_is_exactly_prefixed_and_eight_digits` 閽変綇銆?
**鍏充簬璇佹嵁閲岀殑瀵嗙爜**锛氭帰閽堢殑涓存椂鏁版嵁鐩綍锛坄%TEMP%\reachly-task13-*`锛夊湪璺戝畬鍚庤鏁寸洰褰曞垹闄わ紱`.superpowers/` 閲屼繚鐣欎笅鏉ョ殑鎺㈤拡鏃ュ織/鍐掔儫杈撳嚭鏄?*浜嬪悗鏀瑰啓杩囩殑鍓湰**鈥斺€旈噷闈㈡瘡涓?8 浣嶄复鏃跺瘑鐮侀兘琚浛鎹㈡垚 `REDACTED`锛屽叾浣欒浆褰曞唴瀹逛繚鎸佸師鏍枫€傛墍浠ャ€屾棩蹇楅噷娌℃湁鏄庢枃瀵嗙爜銆嶇幇鍦ㄦ槸**瀵逛繚鐣欏壇鏈垚绔嬬殑浜嬪疄**锛屼笉鏄€屽師鏂囦欢閲屾湰鏉ュ氨娌℃湁銆嶃€?
**缁撹**锛?*璇佸疄**锛堝瘑鐮佷笉鍦ㄤ换浣?`Reachly.exe` 鐨勫懡浠よ閲岋級銆?
### 2.6 寮曟搸宕╂簝鎭㈠ 鈫掋€屽嚭閿欎簡锛氣€︺€? 閲嶈瘯鍙敤锛?*閮ㄥ垎璇佸疄**锛?
**鍛戒护**锛堣繖涓€鏉?*娌℃湁**鐪熻窇寮烘潃锛涗笅闈㈠垪鍑烘湰璇ヨ窇鐨勫懡浠や笌鏇夸唬璇佹嵁锛夛細

```powershell
# 鏈璺戯細瀵硅瘽鏈熼棿鐢ㄤ换鍔＄鐞嗗櫒缁撴潫 agent 寮曟搸锛岀劧鍚庤琚帶鍗＄墖鐘舵€佽
Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -like '*--engine agent*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
```

**棰勬湡**锛氱粨鏉?agent 寮曟搸杩涚▼鍚庯紝琚帶鍗＄墖鏄剧ず銆屽嚭閿欎簡锛?鏂囨>銆嶏紝`閲嶈瘯`锛坄寮€鍚鎺锛夊彲鐐广€?
**瀹為檯**锛?- 鍗＄墖瀵广€屽紩鎿庨潪 0 閫€鍑恒€嶇殑澶勭悊鐢卞崟娴嬭鐩栵細`ui_state::tests::stopping_returns_to_idle_but_a_crash_reports_failure`銆乣failure_status_carries_each_code_sentence`锛? 涓敊璇爜閮藉緱鍒般€屽嚭閿欎簡锛?鏂囨>銆嶏級銆乣an_auto_paused_agent_is_restarted_even_after_a_failed_controller_exit`銆?- 绔埌绔彧楠岃瘉浜嗐€屽仠鎺?agent 寮曟搸鍚庡澹冲瓨娲汇€佸崱鐗囪惤鍒?`Idle`/`Failed`銆乣寮€鍚鎺 鍑虹幇鍦ㄧ晫闈笂銆嶏細`task-13-fix-probe.log` 鐨?`PASS the card ends in Idle/Failed with the start button`銆乣PASS start brings the agent back`銆乣PASS the restarted agent reaches Waiting`锛沗task-13-probe.log` 鐨?`PASS shell survives the stop`銆乣PASS start button appears and is enabled after stop`銆?
**娌℃湁鍋氬埌鐨?*锛堝瀹炲啓锛夛細鎺㈤拡閲屾病鏈夌敤浠诲姟绠＄悊鍣紙`Stop-Process -Force`锛夊己鏉€寮曟搸銆佸啀鏂█鐣岄潰鍑虹幇銆屽嚭閿欎簡锛氣€︺€嶈繖涓€鍙ワ紱鎺㈤拡鑴氭湰閲岀殑 `Kill()` 鍙嚭鐜板湪娓呯悊娈点€傚洜姝ゃ€屽穿婧冦€嶈繖鏉℃槸**鍗曟祴 + 鐩搁偦鐨勭鍒扮璺緞**锛屼笉鏄穿婧冪幇鍦哄疄娴嬨€?
**缁撹**锛?*閮ㄥ垎璇佸疄**銆?
### 2.7 骞跺彂瑙勫垯涓夋潯锛?*閮ㄥ垎璇佸疄**锛?
**鍛戒护**锛歚task-13-probe.ps1` 鐨勩€屽澹宠嚜宸卞彂璧疯繛鎺ャ€嶆锛堢瓑寰呬腑鐐广€岃繛鎺ャ€嶏級涓?`task-13-fix-probe.ps1`锛涘彟澶栦笁鏉¤鍒欑殑瀹屾暣鐘舵€佽縼绉荤敱 `cargo test -p reachly-client` 閲?`ui_state`/`shell` 鐨勫崟娴嬭鐩栥€?
**棰勬湡**锛氣憼宸茶繛鎺ユ椂鐐广€岃繛鎺ャ€嶈鎷掑苟鏄剧ず绾㈠瓧锛涒憽浠呯瓑寰呮椂鐐广€岃繛鎺ャ€嶁啋 琚帶鍏堝仠銆佸嚭绔欑粨鏉熻嚜鍔ㄦ仮澶嶄笖瀵嗙爜鏇存柊锛涒憿鍏堟墜鍔ㄥ仠琚帶鍐嶅嚭绔?鈫?缁撴潫鍚庡仠鍦ㄣ€屾湭寮€鍚€嶏紝涓嶆搮鑷噸寮€銆?
**瀹為檯**锛堥€愭潯锛夛細

1. **琚帶宸茶繛鎺ユ椂鐐广€岃繛鎺ャ€嶁啋 绾㈠瓧鎷掔粷**锛氬崟娴?`ui_state::tests::connecting_while_connected_is_refused_with_a_sentence`锛堣繑鍥?`UiError::AgentBusy`锛屾枃妗堛€屽鏂规鍦ㄦ帶鍒惰繖鍙扮數鑴戯紝缁撴潫鍚庢墠鑳藉彂璧疯繛鎺ャ€嶏級銆乣a_refused_connect_leaves_the_model_untouched`銆乣shell::tests::control_plan_follows_the_agent_card_states`锛坄Connected` 鏃躲€岃繛鎺ャ€嶄繚鎸佸彲鐐癸紝鎵€浠ヨ繖鏉℃枃妗堝彲杈撅級銆傛帰閽?*娌℃湁**鍦ㄣ€屽鏂规鍦ㄦ帶鍒躲€嶇姸鎬佷笅鐐硅繃銆岃繛鎺ャ€嶏紙鎺㈤拡鍙湪 `Waiting` 鏃舵鏌ヤ簡鎸夐挳鍙敤锛夈€?2. **浠呯瓑寰呮椂鐐广€岃繛鎺ャ€嶁啋 鍏堝仠琚帶銆佺粨鏉熷悗鎭㈠涓斿瘑鐮佹洿鏂?*锛氱鍒扮璇佸疄銆俙task-13-probe.log` 鐨?`PASS connect button spawns the controller engine`銆乣PASS auto-paused agent is restarted after the failed connect`锛屼互鍙婃仮澶嶅悗鐨勫紩鎿庢姤浜嗘柊瀵嗙爜锛坄PASSWORD3` 鈮?`PASSWORD2`锛屼袱涓€煎湪鏃ュ織閲岄兘宸?`REDACTED`锛夈€傝繖閲岀殑鍑虹珯鏄?*澶辫触**鐨勶紙瀵嗙爜閿欙級锛屼絾 `auto_paused` 鐨勬仮澶嶈矾寰勭収鏍疯蛋瀹屼簡鈥斺€旇繖姝ｆ槸瑕侀獙鐨勩€岀粨鏉熷悗鎭㈠銆嶃€?3. **鍏堟墜鍔ㄣ€屽仠姝㈣鎺с€嶅啀鍑虹珯 鈫?缁撴潫鍚庡仠鍦ㄣ€屾湭寮€鍚€?*锛氬崟娴?`ui_state::tests::outbound_end_restores_the_agent_only_if_it_was_paused`銆乣a_direct_session_after_a_crash_returns_to_idle_and_clears_the_failure`锛坄auto_paused=false` 鈫?`Paused鈫扞dle`锛屼笉鍙?`SpawnAgent`锛夈€傛帰閽堢殑涓ゆ鍑虹珯閮芥槸銆岀瓑寰呬腑鍙戣捣銆嶏紝**娌℃湁**瑕嗙洊銆屽厛鎵嬪姩鍋滆鎺у啀鍑虹珯銆嶈繖鏉°€?
**缁撹**锛?*閮ㄥ垎璇佸疄**锛堢 2 鏉″疄娴嬶紝绗?1銆? 鏉′负鍗曟祴锛屽叾涓 1 鏉＄己銆屽凡杩炴帴鏃剁偣杩炴帴銆嶇殑鐣岄潰瀹炴祴锛夈€?
### 2.8 澶栧３琚己鏉€ 鈫?寮曟搸鑷閫€鍑猴紱閲嶆柊鎵撳紑鏃犲弻瀹炰緥锛?*閮ㄥ垎璇佸疄**锛?
**鍛戒护**锛堣繖鏉″悓鏍?*娌℃湁**鐪熻窇寮烘潃澶栧３锛夛細

```powershell
# 鏈璺戯細缁撴潫澶栧３杩涚▼鍚庤鏃跺紩鎿庨€€鍑?Stop-Process -Id <shell pid> -Force
# 瀹為檯鐢ㄧ殑鏇夸唬锛歴tdin 绔嬪嵆 EOF 鐨勫啋鐑燂紙绛変簬澶栧３娑堝け鏃跺紩鎿庣湅鍒扮殑 stdin 鐘舵€侊級
$null | & .\target\debug\reachly-agent.exe --events --url ws://127.0.0.1:18081/ws --password <pw>
```

**棰勬湡**锛氱粨鏉熷澹宠繘绋嬪悗 鈮? s 鍐?agent 寮曟搸鍥?stdin EOF 鑷閫€鍑猴紱閲嶅紑涓嶅嚭鐜颁袱涓疄渚嬪湪绛夊緟銆?
**瀹為檯**锛?- **EOF 鍐掔儫**锛圱ask 5锛岀湡瀹?exe銆佺湡瀹炰俊浠ゆ湇鍔★級锛歚--events` 妯″紡銆乻tdin 涓虹┖鏂囦欢锛堢珛鍗?EOF锛夆啋 鍦ㄦ湡闄愬唴閫€鍑恒€侀€€鍑虹爜 0锛宻tdout 鏈?`evt ready` + `evt waiting`锛宻tderr 瀵嗙爜鍖归厤 0锛坄smoke-events2-out.txt`銆乣smoke-events3-out.txt`锛夛紱瀵圭収锛?*涓嶅甫** `--events` 鐨?CLI 鍚屾牱 stdin 绔嬪嵆 EOF 鍗寸户缁繍琛?4 s锛坄smoke-cli-out.txt`锛夛紝璇佹槑鐪嬮棬鐙楀彧鍦ㄨ鐩戠潱妯″紡鍚敤銆?- **鍗曟祴** `reachly-agent::app::tests::the_stop_watcher_reacts_to_stop_and_to_eof`锛歚stop` 涓?EOF 閮界疆鍚屼竴涓?shutdown 鏍囧織锛岃蛋鏃㈡湁 `release_all` 鏀跺熬璺緞銆?- **鍗曞疄渚?*锛歍ask 14 鎺㈤拡 `PASS second instance exits exit=0`銆乣SHELL_WINDOWS=1 REACHLY_PROCESSES=2`銆乣PASS still one shell window`锛坄task-14-probe.log`锛夈€?- **姝ｅ父閫€鍑烘棤娈嬬暀寮曟搸**锛歚task-13-probe.log` 鐨?`PASS closing the shell leaves no engine child after <= 6 s`锛沗task-15-final-cycle.log` 鍗歌浇鍚?`AFTER PROCS=0`銆?
**娌℃湁鍋氬埌鐨?*锛?*澶栧３琚己鏉€锛圱erminateProcess / 浠诲姟绠＄悊鍣ㄧ粨鏉熻繘绋嬶級鏈洿鎺ュ娴?*銆傛帰閽堥噷鐨?`$shell.Kill()` 鍙湪娓呯悊娈碉紝娌℃湁鍦ㄥ悓涓€鏃跺埢瑙傛祴寮曟搸鏄惁鑷閫€鍑恒€備緷鎹槸 Task 5 鐨?EOF 鍐掔儫锛堢湡瀹?exe銆佺嫭绔嬭繘绋嬨€乻tdin 鍏抽棴鍗抽€€鍑猴級涓庣湅闂ㄧ嫍鍗曟祴銆傞闈㈤噷鐨勩€屸墹3 s銆嶄篃娌℃湁绉掕〃绾ц瘉鎹€斺€斿啋鐑熷彧璇佹槑銆屽湪鏈熼檺鍐呴€€鍑恒€嶏紝娌℃湁閲忓叿浣撶鏁般€?
**缁撹**锛?*閮ㄥ垎璇佸疄**銆?
### 2.9 鍗歌浇锛氬揩鎹锋柟寮忋€丷un 鍊笺€佸畨瑁呯洰褰曟秷澶憋紝鐢ㄦ埛鏁版嵁淇濈暀骞舵墦鍗帮紙**璇佸疄**锛?
**鍛戒护**锛歚dist\reachly-m6\鍗歌浇.cmd -Quiet`锛堝畨瑁呭苟杩愯鐫€绋嬪簭锛屼笖棰勭疆浜?`HKCU\...\Run` 鍊间笌妗岄潰蹇嵎鏂瑰紡锛岀敤浠ヨ瘉鏄庤繖涓ら」浼氳娓呮帀锛夈€?
**棰勬湡**锛氬紑濮嬭彍鍗?妗岄潰蹇嵎鏂瑰紡銆乣Uninstall` 娉ㄥ唽琛ㄩ」銆乣Run` 鍊笺€佸畨瑁呯洰褰曞叏閮ㄦ秷澶憋紱`%LOCALAPPDATA%\Reachly` 淇濈暀骞舵墦鍗拌矾寰勩€?
**瀹為檯**锛堝垹闄ら€愯杈撳嚭锛宍task-15-final-uninstall.log`锛夛細

```text
姝ｅ湪鍋滄 Reachly...
宸茬粨鏉?2 涓?Reachly 杩涚▼銆?宸插垹闄わ細...\Start Menu\Programs\Reachly 杩滅▼鍗忓姪.lnk
宸插垹闄わ細C:\Users\huage\Desktop\Reachly 杩滅▼鍗忓姪.lnk
宸插垹闄ゅ嵏杞界櫥璁帮細HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly
宸插垹闄ゅ紑鏈鸿嚜鍚細HKCU:\Software\Microsoft\Windows\CurrentVersion\Run\Reachly
宸插垹闄わ細C:\Users\huage\AppData\Local\Programs\Reachly

Reachly 杩滅▼鍗忓姪宸插嵏杞姐€?閰嶇疆涓庤韩浠芥暟鎹繚鐣欏湪锛欳:\Users\huage\AppData\Local\Reachly
濡傜‘璁や笉鍐嶄娇鐢紝鍙垹闄よ鐩綍锛歳mdir /s /q "%LOCALAPPDATA%\Reachly"
```

鍒犻櫎鍚庣殑澶嶆煡琛屽湪**鍙︿竴浠芥棩蹇?* `task-15-final-cycle.log`锛堝悓涓€杞嵏杞戒箣鍚庣珛鍒绘鏌ワ級锛歚AFTER PROCS=0 DEST=False DATA=True STARTLNK=False DESKTOPLNK=False KEY=False RUN=False` 涓?`DATA_FILES=identity.key, logs\agent.log, logs\client.log`銆傛湭瀹夎鏃堕噸澶嶅嵏杞藉悓鏍?`exit 0`銆佹棤閿欒杈撳嚭锛坄task-15-uninstall-idempotent.log`锛夈€?
**缁撹**锛?*璇佸疄**銆?
### 2.10 闅愮锛氭柇缃戝彲鐢ㄣ€佸彧瑙佷俊浠や笌 TURN銆佹棩蹇楁棤鏄庢枃瀵嗙爜锛?*閮ㄥ垎璇佸疄**锛?
**鍛戒护**锛圱ask 5 鐨?`--events` 鍐掔儫 + 瀵?stderr 鎶撳瘑鐮侊級锛?
```powershell
$null | & .\target\debug\reachly-agent.exe --events --url ws://127.0.0.1:18081/ws --password 12345678 2> fix-events-err.txt 1> fix-events-out.txt
Select-String -Path fix-events-err.txt -Pattern '12345678|one-time password'   # 鏈熸湜 0 琛?Select-String -Path fix-events-err.txt -Pattern 'password'                     # 鐪嬭繕鍓╀粈涔?```

**棰勬湡**锛氬紩鎿庤嚜宸辩殑 stderr 閲屾病鏈変换浣曞瘑鐮佸€硷紱stdout 鍙湁 `evt` 琛岋紱CLI 妯″紡锛堜笉甯?`--events`锛夋墠淇濈暀浜鸿鐨勫瘑鐮佽銆?
**瀹為檯**锛?
```text
fix-events-err.txt : pattern(12345678|one-time password)=0  pattern(password)=1
fix-cli-err.txt    : pattern(12345678|one-time password)=0  pattern(password)=0   (0 瀛楄妭)
task-13-agent.log  : pattern(12345678|one-time password)=0  pattern(password)=0
```

- **鍊煎尮閰?0**锛歚--events` 妯″紡涓?stderr 閲屾棦娌℃湁瀵嗙爜鍊笺€佷篃娌℃湁 `one-time password` 閭ｈ锛坄fix-events-err.txt`锛屽鐓?stdout `fix-events-out.txt` 鍙湁 `evt ...`锛夈€?- 閭?**1 琛?`password`** 鏄?*harness 鍥炴樉**锛屼笉鏄紩鎿庤緭鍑猴細PowerShell 鍦?`NativeCommandError` 璁板綍閲屾妸璋冪敤琛屽師鏍锋妱杩?stderr锛坄+ $null | & $exe --events --url ... --password 1234 ...`锛夛紝鍊艰 PowerShell 鑷繁鐨勬牸寮忓寲鎴柇銆傚垽鎹槸鍚屼竴琛岀殑 `CategoryInfo`/`FullyQualifiedErrorId` 鍓嶇紑鈥斺€斿嚒甯﹁繖涓ゆ牱鐨勯兘鏄?shell 鍥炴樉銆傛墍浠ョ簿纭娉曟槸銆屽紩鎿庤緭鍑洪噷娌℃湁瀵嗙爜銆嶏紝涓嶆槸銆屾枃浠堕噷鎼滀笉鍒?password 杩欎釜璇嶃€嶃€?- 澶栧３渚э細鍙妸 `evt` 琛屼氦缁欑姸鎬佹満銆佸叾浣?stdout 琛屼涪寮冿紙`engine.rs`锛夛紝寮曟搸 stderr 杞啓杩?`agent.log`/`controller.log`锛沗task-13-agent.log` 鐨勫€煎尮閰嶅悓鏍蜂负 0銆?- 鍛戒护琛屾棤瀵嗙爜锛氳 搂2.5銆?
**娌℃湁鍋氬埌鐨?*锛?1. **鑱旂綉浣嶇疆**锛氭纭娉曟槸銆屽澹宠繘绋?*涓嶅垱寤轰换浣曠綉缁滆繛鎺?*銆嶁€斺€斿畠鐨?`Cargo.toml` 閲屾病鏈?`reachly-signaling` / `reachly-transport`锛岃仈缃戝彧鍙戠敓鍦ㄤ袱涓紩鎿庡瓙杩涚▼閲岋紙寮曟搸妯″紡鍏辩敤 `tokio`锛夈€備絾 `reachly-client` 纭疄閾炬帴浜?`tokio`锛屾墍浠?*涓嶈兘**鍐欐垚銆屽澹充笉鎸佹湁浠讳綍缃戠粶渚濊禆銆嶃€?2. **娌℃湁鍦?M6 瀹㈡埛绔笂鍋?`netstat -b` 鎶撳寘**锛堝彧瀵?M5 鐨?CLI 楠屾敹鍋氳繃锛夈€?3. **娌℃湁鐪熺殑鏂綉/绂佺綉鍗″惎鍔ㄥ澹?*锛涖€屾柇缃戜粛鍙敤銆嶆槸浠庛€屽澹充笉鍙戜换浣曡姹傘€嶆帹鍑烘潵鐨勶紝涓嶆槸瀹炴祴銆?4. **娌℃湁瀵?`%LOCALAPPDATA%\Reachly\logs\*` 鍋氬叏閲?`grep password`**锛涙帰閽堢殑鏃ュ織鐩綍宸查殢涓存椂鐩綍鍒犻櫎銆?
**缁撹**锛?*閮ㄥ垎璇佸疄**锛堛€屽瘑鐮佷笉杩涘懡浠よ銆嶃€宍--events` 鐨勫紩鎿庤緭鍑洪噷娌℃湁瀵嗙爜鍊笺€嶅疄娴嬶紱鎶撳寘銆佹柇缃戙€佸叏閲忔棩蹇?grep 鏈仛锛夈€?
### 2.11 閫€鍑哄畨鍏細纭妗嗐€佹棤娈嬬暀寮曟搸銆佸鏂规病鏈夋寜浣忕殑閿紙**閮ㄥ垎璇佸疄**锛?
**鍛戒护**锛堟帰閽堝鏈夋椿鍔ㄤ細璇濈殑澶栧３渚濇 `WM_CLOSE` 鈫?鐐广€屽惁銆嶁啋 鍐?`WM_CLOSE` 鈫?鐐广€屾槸銆嶏級锛?
```powershell
[Probe13]::PostMessage($hwnd, 0x0010, 0, 0)   # WM_CLOSE锛屽脊鍑虹‘璁ゆ
# 璇?#32770 鐨勬枃鏈紝鐒跺悗鍒嗗埆鐐广€屽惁銆?銆屾槸銆?Get-Process Reachly -ErrorAction SilentlyContinue   # 閫€鍑哄悗纭鏃犲紩鎿庢畫鐣?```

**棰勬湡**锛氬脊涓枃纭妗嗭紱銆屽惁銆嶄粈涔堥兘涓嶅叧锛涖€屾槸銆嶈蛋 `stop(5s)` 鍚庨€€鍑轰笖娌℃湁寮曟搸瀛愯繘绋嬫畫鐣欙紱瀵规柟鏈哄櫒涓婁笉鐣欎笅琚寜浣忕殑閿€?
**瀹為檯**锛坄task-13-probe.log`锛夛細

```text
PASS  closing with an active agent asks for confirmation
PASS  exit dialog uses the Chinese confirmation
PASS  No closes the confirmation
PASS  shell stays open after No
PASS  engine stays alive after No
PASS  second close asks again
PASS  Yes exits the shell within the 5 s stop + margin
PASS  closing the shell leaves no engine child after <= 6 s
```

纭妗嗘枃妗堝疄娴嬩负銆屾鍦ㄨ鎺?/ 姝ｅ湪鎺у埗鍙︿竴鍙扮數鑴戯紝纭畾閫€鍑猴紵銆嶏紱`No` 涓嶅叧浠讳綍涓滆タ锛宍Yes` 璧?`stop(5s)` 鍚庨€€鍑恒€?鈥? s 鍐呭紩鎿庤繘绋嬫秷澶憋紙`task-14-probe.log` 鐨?`PASS engine children stop with the shell left=0` 浜︾劧锛夈€?
**娌℃湁鍋氬埌鐨?*锛氥€屽鏂规満鍣ㄦ病鏈夋寜浣忕殑閿€?*鏈洿鎺ラ獙璇?*鈥斺€斿畠闇€瑕佺湡瀹炲绔湪鑷繁鐨勬闈笂瑙傚療閿洏/榧犳爣鐘舵€侊紝鏈満娌℃湁绗簩鍙版満鍣ㄣ€備緷鎹槸 M3 鐨勬敹灏捐矾寰勶細agent 浼氳瘽缁撴潫锛堝惈 shutdown锛夊繀璧?`release_all`锛坄docs/m3-acceptance.md` 閲屻€宎gent 鏀跺熬鐨?`release_all()`銆嶉偅鏉★紝浠ュ強 `crates/reachly-controller/tests/input_wiring.rs::losing_focus_emits_exactly_one_release_all`锛夛紝M6 娌℃湁鏀硅繖鏉¤矾寰勩€傚己鏉€锛堣€屼笉鏄甯?stop锛夌殑閭ｆ潯璺緞鐜板湪鑷冲皯浼?*鏄庣‘鎻愮ず**鍙兘娈嬬暀鎸夐敭锛岃 搂2.13銆?
**缁撹**锛?*閮ㄥ垎璇佸疄**锛堢‘璁ゆ涓庛€屾棤娈嬬暀寮曟搸銆嶆垚绔嬶紱銆屽鏂规満鍣ㄦ病鏈夋寜浣忕殑閿€嶈繖鍗婂彞鏈鐩栵級銆?
### 2.12 澶栧３鑷繁鍙戣捣杩炴帴鐨勬垚鍔熶細璇濓紙鏈満鏇胯韩锛?*璇佸疄**锛屾渶缁堜慨澶嶈ˉ鍏咃級

鍓嶄竴鐗堥獙鏀舵紡浜嗚繖涓€鏉★細鍙湪銆屽瘑鐮佽緭閿欍€嶇殑鍦烘櫙閲岃澶栧３鎷夎捣杩囨帶绔紩鎿庯紙搂2.4锛夛紝浠庢病璁╁澹宠嚜宸?*鎴愬姛**杩炲埌涓€鍙扮洰鏍囥€佽蛋瀹屻€岄殣钘?鈫?瑙嗛绐楀彛 鈫?鍏抽棴 鈫?鍥炴潵銆嶃€傛渶缁堜慨澶嶇敤 task-13 鐨勬浛韬ā寮忚ˉ璺戯細

**鍛戒护**锛歚docs/m6-evidence/fix2-probe.ps1`锛屾楠や笌 task-13 涓€鑷达細

```powershell
.\target\debug\reachly-signaling-server.exe                 # 127.0.0.1:8080
.\target\debug\Reachly.exe                                  # 澶栧３锛堜复鏃?LOCALAPPDATA锛宑onfig.ini 鎸囧悜鏈満淇′护锛?.\target\debug\reachly-agent.exe --url ws://127.0.0.1:8080/ws --identity <tmp>\target.key --password 11111111
# 鍦ㄥ澹抽噷濉浛韬?agent 鐨?ID + 鍥哄畾瀵嗙爜 11111111锛岀偣銆岃繛鎺ャ€?```

**瀹為檯**锛坄fix2-probe-outbound.log`锛?4 涓柇瑷€鍏?PASS锛宍FAILURES=0`锛夛細

```text
PASS  signaling server listens on 8080
PASS  main window appears
PASS  password copy enabled before the outbound session
PASS  the shell shows an 8 digit password
PASS  standalone target agent is registered  id=360104371
PASS  connect starts the controller engine  pid=23900
      CONTROLLER_CMDLINE="...\Reachly.exe" --engine controller --url ws://127.0.0.1:8080/ws
                        --target 360104371 --password-stdin --events
PASS  controller reaches media_ready (video window titled Reachly)  hwnd=3083352
PASS  the shell hides while the video window is up
PASS  closing the video window ends the controller engine
PASS  the shell returns after the session
PASS  the auto-paused agent restarts after the outbound session
PASS  password copy is enabled again
PASS  the restarted agent has a new password
```

- 瑙嗛绐楀彛鏍囬鏄?**Reachly**锛堟帶绔紩鎿庣殑榛樿鏍囬宸蹭粠 `Reachly Controller` 鏀规垚 `Reachly`锛夛細鎴浘 `fix2-outbound-video.png`銆俙PrintWindow` 鎶撲笉鍒?D3D11 swapchain 鐨勫儚绱狅紙鐢婚潰鏄櫧鐨勶級锛屾墍浠ヨ繖鏉″彧璇佹槑绐楀彛瀛樺湪銆佸獟浣撳凡灏辩华锛屼笌 task-13 鐨勫彛寰勪竴鑷达紙褰撴椂涔熸槸鎷?`hwnd` + `exited=False` 褰撹瘉鎹級銆?- 澶栧３鍥炴潵鍚?2 绉掑唴鎴浘 `fix2-outbound-return.png`锛氶〉鑴氭槸 **銆屽瘑鐮佸凡鏇存柊銆?*锛坰pec 搂9.6锛夛紝琚帶鍗＄墖鍥炲埌銆岀瓑寰呭鏂硅繛鎺ャ€嶅苟鏄剧ず**鏂板瘑鐮?*銆?- 瑙傚療鍒扮殑鎻愮ず椤哄簭锛氭帶绔紩鎿庡厛鍙?`evt ended` 鏃跺澹冲啓銆屼細璇濆凡缁撴潫銆嶏紝浣嗗悓涓€鎵圭殑 `Exited` 绱ф帴鐫€瑙﹀彂 `auto_paused` 閲嶅紑骞跺啓銆屽瘑鐮佸凡鏇存柊銆嶏紝**鍚庝竴鏉¤鐩栧墠涓€鏉?*鈥斺€旀墍浠ヨ嚜鍔ㄦ仮澶嶇殑鍦烘櫙涓嬮〉鑴氬彧鐣欍€屽瘑鐮佸凡鏇存柊銆嶏紱闈炶嚜鍔ㄦ仮澶嶇殑鐙珛浼氳瘽鎵嶇湅鍒般€屼細璇濆凡缁撴潫銆嶃€傝繖鏄崟琛屾彁绀虹殑鏃㈡湁鍙栬垗锛岃鍦ㄨ繖閲屼互鍏嶅楠屾椂浠ヤ负銆屼細璇濆凡缁撴潫銆嶄涪浜嗐€?
**娌℃湁鍋氬埌鐨?*锛氫粛鏄?*鍗曟満鏇胯韩**鈥斺€旂洰鏍?agent 涓庡澹冲湪鍚屼竴鍙版満鍣ㄣ€佷俊浠ゅ湪 `127.0.0.1`锛涜法鍏綉/鎵撴礊/涓户銆佺湡瀹炶緭鍏ユ敞鍏ャ€佸壀璐存澘鍐呭閮芥病鏈夐獙锛堣 搂5 绗?1 鏉★級銆?
**缁撹**锛?*璇佸疄**锛堥檺瀹氫负鍗曟満鏇胯韩锛涜法鍏綉鐗堟湰浠嶆湭瑕嗙洊锛夈€?
### 2.13 閰嶇疆鏂囦欢璇讳笉浜嗭細涓嶉潤榛橀€€鍑猴紙**璇佸疄**锛屾渶缁堜慨澶嶈ˉ鍏咃級

**鍛戒护**锛氬悓涓€浠?`fix2-probe.ps1 -ConfigReset`锛氫复鏃?`LOCALAPPDATA` 閲屾斁涓€浠藉潖 `config.ini`锛坄signaling=http://nope`锛屽凡鐭ラ敭闈炴硶锛夛紝鐒跺悗鍚姩澶栧３銆?
**棰勬湡**锛氬脊涓枃瀵硅瘽妗嗭紙鏍囬 Reachly銆佹鏂囪鏄庡凡鎭㈠榛樿璁剧疆銆佷笉鍑虹幇 INI 閿悕锛夛紱鐐广€岀‘瀹氥€嶅悗澶栧３鐓у父鎵撳紑銆佺敤榛樿閰嶇疆鎷夎捣琚帶寮曟搸锛岄〉鑴氭樉绀恒€岄厤缃枃浠跺凡閲嶇疆銆嶃€?
**瀹為檯**锛坄fix2-probe-config.log`锛?0 涓柇瑷€鍏?PASS锛宍FAILURES=0`锛夛細

```text
PASS  config reset dialog appears  hwnd=3017912
PASS  dialog caption is Reachly  Reachly
PASS  dialog explains the reset
PASS  dialog shows no INI key name
PASS  the dialog closes on OK
PASS  the shell still opens after a broken config
PASS  the shell continues with default config and starts the agent
```

鎴浘锛歚fix2-config-reset-dialog.png`锛堝璇濇鍘熸枃銆岄厤缃枃浠舵棤娉曡鍙栵紝宸叉仮澶嶉粯璁よ缃€傝鍦ㄨ缃噷閲嶆柊濉啓鏈嶅姟鍣ㄥ湴鍧€銆傘€嶏級涓?`fix2-config-reset-notice.png`锛堥〉鑴氥€岄厤缃枃浠跺凡閲嶇疆銆嶃€佸崱鐗囥€岀瓑寰呭鏂硅繛鎺ャ€嶏級銆?
**缁撹**锛?*璇佸疄**锛堝璇濇涓庨〉鑴氫袱澶勯兘鏈夛紝涓斿澹虫病鏈夐€€鍑猴級銆?
---

## 3. 宸蹭慨澶嶇殑缂洪櫡锛堥獙鏀舵椂鍙戠幇锛屾渶缁堜慨澶嶆彁浜ゅ鐞嗭級

`Model::on_controller_exit(code != 0)` 鏇炬棤鏉′欢鎶婃帶绔崱鐗囩疆涓?`Failed(Internal)`锛岃鐩栧厛鍒扮殑 `Failed(Auth/Offline/Signaling/...)`锛涜鎺у崱鐗囧悓鏍蜂細鎶?`evt fatal` 鐨勫叿浣撻敊璇爜鎹㈡垚 `internal`銆傚悗鏋滐細鎺х寮曟搸鍥?*閴存潈澶辫触**閫€鍑哄悗锛岀晫闈笂鐪嬪埌鐨勬槸銆岀▼搴忓嚭浜嗙偣闂鈥︺€嶈€屼笉鏄€屽瘑鐮佷笉瀵光€︺€嶃€?
- 淇锛坄fix(client): keep failure codes, warn on forced stops, redact secrets`锛夛細涓ゅ紶鍗＄墖閮?*淇濈暀宸茬粡鏄剧ず鐨?`Failed(code)`**锛涢€€鍑虹爜 0 璺熷湪 fatal 鍚庨潰涔熶繚鐣欏叿浣撳け璐ワ紙spec 搂6.3 鐨勬甯搁『搴忔槸 fatal 鈫?閫€鍑?1锛夈€傚悓涓€鎵?drain 閲?`Exited` 鍏堜簬 `Fatal` 鍒拌揪鏃讹紝瑙ｉ噴杩欐閫€鍑虹殑 `Fatal` 浠嶄細琚姸鎬佹満鎺ュ彈锛坰tdout 绾跨▼涓庣瓑寰呯嚎绋嬬珵浜夐€氶亾锛夈€?- 鍗曟祴锛歚ui_state::tests::controller_failure_uses_the_error_code_and_exit_status`锛堝凡鏀逛负閽変綇鏂拌涓猴級銆乣an_agent_fatal_survives_the_following_exit`銆乣a_controller_fatal_survives_a_zero_exit_code`銆乣shell::tests::a_late_fatal_still_explains_the_exit`銆?- **浠嶇己**锛氱鍒扮鏂█**绾㈠瓧鍐呭**銆偮?.4 鐨勬帰閽堟病璇荤孩瀛楋紱鏈€缁堜慨澶嶇殑鎺㈤拡璺戠殑鏄垚鍔熶細璇濓紙搂2.12锛夛紝娌℃湁閲嶈窇瀵嗙爜閿欒鍦烘櫙銆傛枃妗堜笌鐘舵€佹満鐢卞崟娴嬮拤浣忥紝鐣岄潰鍍忕礌鏈疄娴嬨€?
---

## 4. 涓夋潯浜や粯鍛戒护

杩愯鐜锛歐indows PowerShell 5.1锛宍$env:PATH` 鍓嶇疆 `.cargo\bin` 涓?`C:\msys64\mingw64\bin`锛寃orktree `C:\wanghuazheng\reachly\.agents\worktrees\m6-client`锛岀鐩樺墿浣欑害 32 GB銆?
```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### 4.1 `cargo fmt --all --check` 鈫?閫氳繃

```text
$ cargo fmt --all --check
锛堟棤杈撳嚭锛?FMT_EXIT=0
```

### 4.2 `cargo clippy --workspace --all-targets -- -D warnings` 鈫?閫氳繃

```text
$ cargo clippy --workspace --all-targets -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 21.17s
CLIPPY_EXIT=0
```

锛坄-D warnings` 鐢熸晥锛屾病鏈変换浣?warning 琛岋紱`Finished` 涔嬪悗娌℃湁鍛婅姹囨€汇€傦級

### 4.3 `cargo test --workspace` 鈫?閫氳繃

```text
$ cargo test --workspace
    Finished `test` profile [unoptimized + debuginfo] target(s) in 1m 01s
...
test result: ok. 86 passed; 0 failed; 1 ignored; ...     # reachly-agent lib
...
test result: ok. 67 passed; 0 failed; 0 ignored; ...     # reachly-client lib
test result: ok. 1 passed; 0 failed; ...                 # reachly-client main
test result: ok. 2 passed; 0 failed; ...                 # reachly-client tests/cli_contract.rs
...
TEST_EXIT=0
```

**鎸?crate 姹囨€?*锛堟湰娆¤繍琛岀殑瀹屾暣鍙ｅ緞锛屽惈鍗曞厓娴嬭瘯銆侀泦鎴愭祴璇曚笌 doc-test锛夛細

| crate | passed | failed | ignored |
|---|---:|---:|---:|
| reachly-agent | 129 | 0 | 1 |
| reachly-capture-bench | 13 | 0 | 0 |
| reachly-capture-win | 42 | 0 | 0 |
| reachly-client | 70 | 0 | 0 |
| reachly-controller | 118 | 0 | 3 |
| reachly-decode-win | 23 | 0 | 1 |
| reachly-encode-win | 26 | 0 | 2 |
| reachly-engine-events | 3 | 0 | 0 |
| reachly-input-win | 83 | 0 | 0 |
| reachly-protocol | 55 | 0 | 0 |
| reachly-session | 86 | 0 | 0 |
| reachly-signaling | 19 | 0 | 0 |
| reachly-signaling-server | 37 | 0 | 0 |
| reachly-transport | 62 | 0 | 0 |
| doc-tests锛?3 涓?crate 鍚堣锛?| 2 | 0 | 0 |
| **鍚堣** | **768** | **0** | **7** |

- 7 涓?`ignored` 鍒嗗埆鏄細鐪熷疄 DPAPI 寰€杩旓紙`reachly-agent::identity::dpapi_round_trip`锛夈€佺湡瀹炵獥鍙?GPU 鐨勪笁鏉★紙controller 鐨?pipeline銆乺enderer銆亀indow锛夈€佺湡瀹?MFT 缂栫爜鍣ㄤ袱鏉★紙encode-win 鐨?forced-IDR 涓?GPU 绛惧悕锛夈€佺湡瀹炶В鐮佸櫒涓€鏉★紙decode-win 鐨?`real_decode`锛夈€傚畠浠兘鑷甫鍓嶇疆鏉′欢璇存槑锛屼笉鏄鎷挎潵鎺╃洊澶辫触锛坄cargo test --workspace` 浠嶇劧鍒楀嚭瀹冧滑锛夈€?- 鏈**涓嶆槸浠庨浂鐨勫喎鏋勫缓**锛歚target/` 閲屽凡鏈夊墠搴忎换鍔＄殑 debug 浜х墿锛屾墍浠?`test` profile 缂栬瘧鍙敤浜?1m 01s锛涙姤鍛婇噷涓嶅亣瑁呰繖鏄喎鍚姩鏁板瓧銆傜湡姝ｅ喎鍚姩鐨勬槸 Task 14 鐨?release 鏋勫缓锛?m 29s锛岃 `task-14-build.log`锛夈€?- **鏈€缁堜慨澶嶆彁浜ゅ悗澶嶈窇**锛堝悓涓€鍛戒护銆佸悓涓€ worktree锛宍fix2-workspace-test.log`锛夛細`TEST_EXIT=0`锛?*76 涓?suite / 778 passed / 0 failed / 7 ignored**銆傛瘮涓婅〃澶?10 鏉★細`reachly-engine-events` +2锛圖ebug 鑴辨晱锛夈€乣reachly-client` +8锛堜袱寮犲崱鐗囩殑澶辫触鐮佷繚鐣欍€佸瘑鐮佹洿鏂版彁绀恒€佹墜鍔ㄥ仠姝㈠悗鍑虹珯銆佽繜鍒?Fatal銆佺姸鎬佽瀹藉害銆侀厤缃洖閫€锛屼互鍙?`main` 鐨勪袱鏉★級銆備笂琛ㄦ寜 crate 鐨勬暟瀛椾繚鎸?Task 16 閭ｆ鐨勫彛寰勶紝娌℃湁鍥炲～銆?- 涓夋潯鍛戒护鐨勮緭鍑哄師鏂囷細`task-16-fmt.log`銆乣task-16-clippy.log`銆乣task-16-test.log`锛堝悓鐩綍锛夛紱鏈€缁堜慨澶嶅悗鐨勪笁鏉″懡浠よ緭鍑哄湪 `fix2-fmt.log` / `fix2-clippy.log` / `fix2-workspace-test.log`銆備笂闈唬鐮佸潡閲岀殑 `...` 鏄渷鐣ユ帀鐨勫叾浣?suite 琛岋紝娌℃湁鏀瑰啓浠讳綍鏁板瓧銆?
---

## 5. 宸茬煡鏈鐩栭」

浠ヤ笅閮芥槸**娌℃湁璇佹嵁**鐨勪笢瑗匡紝涓嶈褰撲綔涓氬凡瀹屾垚锛?
1. **鐪熷疄涓ゅ彴鏈哄櫒璺ㄥ叕缃?*锛歁6 瀹㈡埛绔彧鏈夊崟鏈烘浛韬紙鏈満淇′护 + CLI 鎺х锛夌殑浼氳瘽璇佹嵁锛涜法鍏綉鎵撴礊銆乀URN 涓户銆佸弻鏂归槻鐏/璺敱鍣ㄥ樊寮傚叏閮ㄦ湭楠屻€?2. **杩炵画 8 灏忔椂**绋冲畾鎬э細涓€娆′細璇濆彧璺戜簡绉掔骇鍒板垎閽熺骇锛涢暱鏃舵硠婕忥紙鍐呭瓨銆佸彞鏌勩€佺紪鐮佸櫒閲嶅缓锛夋湭娴嬨€?3. **SmartScreen**锛氫骇鐗╂槸鏈湴鏋勫缓銆佹病鏈?MOTW锛岃摑妗嗘棤娉曞湪鏈満澶嶇幇锛涗篃娌℃湁浠ｇ爜绛惧悕璇佷功锛孯EADME 鍙啓浜嗐€屾洿澶氫俊鎭?鈫?浠嶈杩愯銆嶇殑瑙ｉ櫎姝ラ銆?4. **璺ㄥ叕缃戞墦娲?*锛氫笌绗?1 鏉″悓鍥狅紱M5 鐨勪腑缁?鐩磋繛楠屾敹鏄袱涓?CLI bin 鐨勪簨锛屼笉瑕嗙洊澶栧３銆?5. **鎸変綇鐨勯敭鍦ㄥ己鏉€鍚庣殑閲婃斁**锛氭甯?`stop` 璺緞鏈?`release_all`锛涘澹宠寮烘潃鏃跺紩鎿庨潬 stdin EOF 璧板悓涓€鏉℃敹灏撅紝浣嗐€屾寜浣忔煇閿?+ 寮烘潃 + 瀵圭瑙傚療銆嶈繖鏉′粠鏈疄娴嬨€?6. **闊抽銆佹棤浜哄€煎畧**锛氶潪 M6 鐩爣锛圡6 spec 搂1 闈炵洰鏍囷級锛屾湭瀹炵幇銆佹湭楠屻€?7. **澶栧３琚己鏉€**锛堜笌绗?5 鏉＄浉鍏充絾鐙珛锛夛細鍙仛浜?EOF 鍐掔儫涓庡崟瀹炰緥锛屾病鍋氥€岀粨鏉熷澹宠繘绋?鈫?璁℃椂寮曟搸閫€鍑恒€嶇殑瀹炴祴銆?8. **`netstat -b` 鎶撳寘 / 鐪熸柇缃戝惎鍔?*锛歁6 瀹㈡埛绔笂鏈仛锛堣 搂2.10锛夈€?9. **杩愯鏈熸棩蹇楃殑鍏ㄩ噺 grep**锛氫繚鐣欑殑杞綍鍓湰宸茬粡鏀瑰啓杩囷紙瀵嗙爜鍊?鈫?`REDACTED`锛夛紝鎵€浠ャ€屼繚鐣欏壇鏈噷娌℃湁鏄庢枃瀵嗙爜銆嶆槸鏋勯€犲嚭鏉ョ殑浜嬪疄锛?*娌℃湁**瀵圭湡瀹炶繍琛屾椂浜х敓鐨?`%LOCALAPPDATA%\Reachly\logs\*` 鍋氫竴娆″叏閲忔壂鎻忥紙閭ｄ簺鏃ュ織闅忎复鏃剁洰褰曞垹浜嗭紝涔熸病鏈夊湪鐢熶骇閰嶇疆涓嬪鐜颁竴娆★級銆?10. **寮曟搸宕╂簝鐜板満**锛氭病鏈夌敤浠诲姟绠＄悊鍣ㄥ己鏉€寮曟搸骞舵埅鍥俱€屽嚭閿欎簡锛氣€︺€嶏紙瑙?搂2.6锛夈€?11. **璁剧疆瀵硅瘽妗嗙殑鏁呴殰娉ㄥ叆**锛氫繚瀛樺け璐ャ€佹敞鍐岃〃鍐欏叆澶辫触銆佹樉绀哄櫒鏋氫妇澶辫触杩欎簺鍒嗘敮鍙湁浠ｇ爜璺緞瀹℃煡涓庣函妯″瀷鍗曟祴锛屾病鏈夌湡鐨勬瀯閫犲彧璇荤洰褰?鍧忔潈闄?鏃犳樉绀哄櫒锛坄task-12-report.md` 搂5锛夈€?12. **澶氭樉绀哄櫒**锛氶獙鏀舵満鍙湁涓€鍧楄櫄鎷熸樉绀哄櫒锛涙崲灞?缂栫爜鍣ㄩ噸寤?IDR 鍦?M4 灏辫涓烘湭瑕嗙洊锛孧6 娌℃湁鏀瑰彉杩欎竴鐐广€?13. **澶栧３鑷繁鍙戣捣杩炴帴鐨勬垚鍔熶細璇?*锛氬墠涓€鐗堥獙鏀舵病鏈夎鐩栵紙鍙獙杩囥€屽瘑鐮佽緭閿欍€嶇殑澶辫触璺緞锛夛紱鏈€缁堜慨澶嶇敤鏈満鏇胯韩琛ヨ窇锛?*鎴愬姛璺緞宸茶鐩?*锛堝澹崇偣杩炴帴 鈫?鎺х寮曟搸杩炰笂鏇胯韩 agent 鈫?濯掍綋灏辩华 鈫?澶栧３闅愯棌 鈫?瑙嗛绐楀彛 鈫?鍏崇獥 鈫?澶栧３鍥炴潵 鈫?`auto_paused` 閲嶅紑涓斿瘑鐮佹洿鏂帮級锛岃瘉鎹 搂2.12銆?*浠嶆湭瑕嗙洊**鐨勬槸瀹冪殑**璺ㄥ叕缃?*鐗堟湰锛堜笌绗?1 鏉″悓鍥狅級銆佺湡瀹炶緭鍏?鍓创鏉垮唴瀹癸紝浠ュ強銆岄〉鑴氬悓鏃剁湅鍒般€庝細璇濆凡缁撴潫銆忎笌銆庡瘑鐮佸凡鏇存柊銆忋€嶁€斺€斿崟琛屾彁绀哄彧鏈夊悗涓€鏉¤兘鍋滅暀锛屽師鍥犺 搂2.12銆?
---

## 6. 澶嶇幇鎸囧紩

- 鎺㈤拡鑴氭湰锛堟湭鎻愪氦锛屽湪 `docs/m6-evidence/`锛夛細`task-13-probe.ps1`銆乣task-13-startup-probe.ps1`銆乣task-13-fix-probe.ps1`銆乣task-14-probe.ps1`銆?- 鎵撳寘/瀹夎/鍗歌浇锛歚scripts/package.ps1`銆乣installer/瀹夎.cmd`銆乣installer/鍗歌浇.cmd`銆?- 鏈枃浠?搂2 鐨勬瘡涓€鏉￠兘鑳藉湪涓婅〃鏃ュ織閲屾壘鍒板師鏂囷紱濡傛灉鏃ュ織涓庢湰鏂囦欢鍐茬獊锛屼互鏃ュ織涓哄噯銆?
---

## 7. 修复记录：上一台控端离开后无法再接受新控端

- **现象**：第一台控端结束（被关闭/断开）后，第二台控端连接时受控端不再回应；控端等 `AuthResult` 5 s 超时，界面只显示通用错误。此后每次连接都超时。
- **根因**：会话期 ICE 管道持有信令接收端，只在传输析构或信令关闭时退出；媒体后端会保留传输（`WebrtcMedia::answerer`），管道因此永不退出，`AgentSession::reclaim_incoming` 一直等待。同时管道把新会话的 `AuthChallenge` 当作未知消息丢弃。控端正常退出时也不发送 `Abort`，受控端只能等 ICE restart 的约 13 s 宽限 + answer 超时才结束会话；而且即使收到 `Abort`、关闭了媒体传输，关闭本身也不会产生 bin 能观察到的终止事件，必须把 ICE restart 状态置为 `Closed` 才能结束会话。
- **复现**：同一受控端顺序连两台控端；第一台 `AcceptedSession` 析构后，第二台 `negotiate` 在 5 s 预算内等不到 `AuthResult`。回归测试：`facade_loopback::a_second_controller_is_accepted_after_the_first_accepted_session_is_dropped`、`a_retained_transport_does_not_block_the_next_controller_while_the_old_one_is_still_up` 与 `a_controller_abort_ends_the_session_and_the_next_controller_is_accepted`（最后一个覆盖控端 `Abort` 结束会话后立即重连）。
- **修复**：`AcceptedSession::drop`/`close` 通过 `watch` 通知 ICE 管道结束；管道退出时交还 `(信令接收端, 待处理信封)`，收到 `AuthChallenge` 时把整条信封放进 pending 再退出，下一次 `accept_one` 先消费 pending；控端在正常结束路径发送 `Abort{session_id}`，受控端收到后发布 `IceRestartState::Closed("the controller left")` 结束会话（关闭传输本身不产生会话循环能观察到的事件），再由管道交还接收端、把之后的挑战交给下一次 `accept_one`。
