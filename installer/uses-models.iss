; The step of ainit Models in the installers of the programs that use it: Taskbar, ainitShot and the
; agent (docs/design.md, section 12). Each takes this file as a copy at a commit, as it takes the
; client crate, and includes it before its own [Files] and [Run]:
;
;   #define UsesModelsAppId "ainitTaskbar"
;   #define UsesModelsName "Taskbar"
;   #define UsesModelsSetup "..\tmp\models-0.1.0-windows-x64-setup.exe"
;   #include "uses-models.iss"
;
;   UsesModelsAppId      the AppId of the including installer: the program's name in the list of
;                        programs and in its hello;
;   UsesModelsName       the program's name for people; where a language has its own, it is a line of
;                        [CustomMessages] after the #include: ru.UsesModelsName=...;
;   UsesModelsSetup      the installer of ainit Models to carry inside, which the program's build
;                        took from models.ainit.tech and checked by its SHA-256 and signature; its
;                        version is read from the file;
;   UsesModelsLanguages  only if the installer lacks some of the languages of Taskbar, which this
;                        file speaks: the names in its [Languages] of those it has, out of
;                        "en,ar,es,fr,ru,zh". A language named otherwise gets the English texts.
;
; That is all: the step hooks the events of Inno Setup 6.7 itself, beside the installer's own.
; - An installation and every update put the program in the list, then install ainit Models
;   silently if it is missing or older than the one inside, and only then run the [Run] of the
;   including script, which starts the program. If ainit Models can't be installed, the program is
;   installed all the same: its section Models says that ainit Models is missing and offers it.
; - The uninstaller, once the files of the program and its record are gone, strikes it out of the
;   list, and with it the programs that Windows has no record of any more. If nobody is left, it
;   removes ainit Models, and asks whether to erase the downloaded models, if there are any, "Yes"
;   by default; a silent one erases them without asking.
;
; The installer of ainit Models includes this file too, without the defines: it takes only what
; both kinds of uninstallers need, how much the models take and how they are erased.

#ifndef UsesModelsLanguages
  #define UsesModelsLanguages "en,ar,es,fr,ru,zh"
#endif
#define UsesModelsSpeaks(str Language) Pos("," + Language + ",", "," + UsesModelsLanguages + ",") > 0

[CustomMessages]
; In English, and so in every language without a line of its own below.
ModelsGB=%1 GB
ModelsMB=%1 MB
ModelsPoint=.
ModelsTake=The models take %1 on drive %2.
UsesModelsInstalling=Installing ainit Models...
UsesModelsLast=%1 was the last program of ainit that uses ainit Models, so ainit Models is removed with it.%n%nErase the downloaded models too?
UsesModelsLeft=%1 was the last program of ainit that uses the downloaded models.%n%nErase them too?
#if UsesModelsSpeaks("ar")
ar.ModelsGB=%1 غيغابايت
ar.ModelsMB=%1 ميغابايت
ar.ModelsTake=تشغل النماذج %1 على القرص %2.
ar.UsesModelsInstalling=جارٍ تثبيت ainit Models...
ar.UsesModelsLast=كان %1 آخر برنامج من برامج ainit يستخدم ainit Models، لذلك يُزال ainit Models معه.%n%nهل تريد حذف النماذج التي تم تنزيلها أيضًا؟
ar.UsesModelsLeft=كان %1 آخر برنامج من برامج ainit يستخدم النماذج التي تم تنزيلها.%n%nهل تريد حذفها أيضًا؟
#endif
#if UsesModelsSpeaks("es")
es.ModelsPoint=,
es.ModelsTake=Los modelos ocupan %1 en la unidad %2.
es.UsesModelsInstalling=Instalando ainit Models...
es.UsesModelsLast=%1 era el último programa de ainit que usa ainit Models, así que ainit Models se elimina con él.%n%n¿Borrar también los modelos descargados?
es.UsesModelsLeft=%1 era el último programa de ainit que usa los modelos descargados.%n%n¿Borrarlos también?
#endif
#if UsesModelsSpeaks("fr")
fr.ModelsGB=%1 Go
fr.ModelsMB=%1 Mo
fr.ModelsPoint=,
fr.ModelsTake=Les modèles occupent %1 sur le disque %2.
fr.UsesModelsInstalling=Installation d'ainit Models...
fr.UsesModelsLast=%1 était le dernier programme d'ainit à utiliser ainit Models, qui est donc supprimé avec lui.%n%nEffacer aussi les modèles téléchargés ?
fr.UsesModelsLeft=%1 était le dernier programme d'ainit à utiliser les modèles téléchargés.%n%nLes effacer aussi ?
#endif
#if UsesModelsSpeaks("ru")
ru.ModelsGB=%1 ГБ
ru.ModelsMB=%1 МБ
ru.ModelsPoint=,
ru.ModelsTake=Модели занимают %1 на диске %2.
ru.UsesModelsInstalling=Установка программы «Модели ainit»...
ru.UsesModelsLast=%1 — последняя программа ainit, которой была нужна программа «Модели ainit», поэтому она тоже удаляется.%n%nСтереть и скачанные модели?
ru.UsesModelsLeft=%1 — последняя программа ainit, которой были нужны скачанные модели.%n%nСтереть и их?
#endif
#if UsesModelsSpeaks("zh")
zh.ModelsTake=模型在磁盘 %2 上占用 %1。
zh.UsesModelsInstalling=正在安装 ainit Models...
zh.UsesModelsLast=%1 是最后一个使用 ainit Models 的 ainit 程序，因此 ainit Models 会随之卸载。%n%n是否同时删除已下载的模型？
zh.UsesModelsLeft=%1 是最后一个使用已下载模型的 ainit 程序。%n%n是否同时删除这些模型？
#endif

[Code]
const
  UninstallRecords = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\';
  ModelsRecord = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\ainit-models_is1';
  { The section of ainit Models in the registry. The program writes there where its store is and how
    many bytes it takes, Store and StoreBytes, for the uninstallers; the list of the programs that
    use it belongs to their installers. }
  ModelsKey = 'Software\ainit\models';
  ModelsPrograms = 'Software\ainit\models\Programs';

{ The folder of the program's data: its settings, its logs and, unless a person moved it, its
  store. }
function ModelsData: String;
begin
  Result := ExpandConstant('{localappdata}\ainit\models');
end;

{ The folder of the downloaded models and engines, wherever it was moved. }
function ModelsStore: String;
var
  Store: String;
begin
  if RegQueryStringValue(HKCU, ModelsKey, 'Store', Store) and (Store <> '') then
    Result := RemoveBackslashUnlessRoot(Store)
  else
    Result := ModelsData + '\store';
end;

{ How many bytes the store takes, as the program wrote it, a number or its digits; 0 if it wrote
  nothing. Inno Setup has no function for a QWORD: it is read as its bytes, the lowest first. }
function ModelsBytes: Int64;
var
  Digits: String;
  Bytes: AnsiString;
  I: Integer;
begin
  Result := 0;
  if RegQueryStringValue(HKCU, ModelsKey, 'StoreBytes', Digits) then
    Result := StrToInt64Def(Digits, 0)
  else if RegQueryBinaryValue(HKCU, ModelsKey, 'StoreBytes', Bytes) then
    for I := Length(Bytes) downto 1 do
      Result := Result * 256 + Ord(Bytes[I]);
end;

{ A size as the sections Models of the programs show it: "2.7 GB", "945 MB", a gigabyte being a
  billion bytes. }
function ModelsSize(Bytes: Int64): String;
var
  Tenths: Int64;
begin
  if Bytes < 1000000000 then
    Result := FmtMessage(CustomMessage('ModelsMB'), [IntToStr((Bytes + 500000) div 1000000)])
  else
  begin
    Tenths := (Bytes + 50000000) div 100000000;
    Result := FmtMessage(CustomMessage('ModelsGB'), [
      IntToStr(Tenths div 10) + CustomMessage('ModelsPoint') + IntToStr(Tenths mod 10)]);
  end;
end;

{ The end of a question about the data: how much the models take and on which drive. Empty if the
  program didn't write it. }
function ModelsTake: String;
var
  Drive: String;
begin
  Result := '';
  if ModelsBytes > 0 then
  begin
    Drive := ExtractFileDrive(ModelsStore);
    StringChangeEx(Drive, ':', '', True);
    Result := #13#10#13#10 + FmtMessage(CustomMessage('ModelsTake'), [ModelsSize(ModelsBytes), Drive]);
  end;
end;

{ Erases a folder with all that is in it. A worker of the program that still ends holds its files a
  little longer: what is left is tried again for up to ten seconds. }
procedure EraseModelsFolder(Folder: String);
var
  Tries: Integer;
begin
  Tries := 0;
  while not DelTree(Folder, True, True, True) and DirExists(Folder) and (Tries < 40) do
  begin
    Sleep(250);
    Tries := Tries + 1;
  end;
end;

{ Erases the downloaded models, wherever their store lies, and the rest of the program's data. The
  store is a folder of the program's own, but its path comes from the registry: a whole drive, or a
  folder that the data of this person's other programs lie in, is never erased for it. }
procedure EraseModels;
var
  Store: String;
begin
  Store := ModelsStore;
  if (ExtractFileDrive(Store) = '') or (RemoveBackslash(Store) = ExtractFileDrive(Store)) or
    PathStartsWith(AddBackslash(ModelsData), AddBackslash(Store), True) then
    Log('Not erased as the store of ainit Models, being no folder of its own: ' + Store)
  else
    EraseModelsFolder(Store);
  EraseModelsFolder(ModelsData);
  RemoveDir(ExpandConstant('{localappdata}\ainit'));
  RegDeleteValue(HKCU, ModelsKey, 'Store');
  RegDeleteValue(HKCU, ModelsKey, 'StoreBytes');
end;

{ Removes the section of ainit Models from the registry, unless its list still has programs. }
procedure ForgetModels;
var
  Programs: TArrayOfString;
begin
  if not RegGetSubkeyNames(HKCU, ModelsPrograms, Programs) or (GetArrayLength(Programs) = 0) then
  begin
    RegDeleteKeyIncludingSubkeys(HKCU, ModelsKey);
    RegDeleteKeyIfEmpty(HKCU, 'Software\ainit');
  end;
end;

#ifdef UsesModelsAppId
#ifndef UsesModelsName
  #error uses-models.iss needs UsesModelsName, the program's name for people
#endif
#ifndef UsesModelsSetup
  #error uses-models.iss needs UsesModelsSetup, the installer of ainit Models to carry inside
#endif
#define UsesModelsVersion Str(GetVersionNumbersString(UsesModelsSetup))
#if UsesModelsVersion == ""
  #error UsesModelsSetup names no installer of ainit Models: the file is missing or has no version
#endif

[CustomMessages]
UsesModelsName={#UsesModelsName}

[Files]
Source: "{#UsesModelsSetup}"; DestDir: "{tmp}"; DestName: "models-setup.exe"; Check: ModelsMissingOrOlder; Flags: deleteafterinstall

[Run]
; The same command as that of the client's install(). Its exit code goes only to the log.
Filename: "{tmp}\models-setup.exe"; Parameters: "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART"; StatusMsg: "{cm:UsesModelsInstalling}"; Check: ModelsMissingOrOlder; Flags: skipifdoesntexist

[Code]
{ Whether ainit Models isn't installed, or is older than the one inside. }
function ModelsMissingOrOlder: Boolean;
var
  Version: String;
  Installed, Inside: Int64;
begin
  Result := not RegQueryStringValue(HKCU, ModelsRecord, 'DisplayVersion', Version) or
    not StrToVersion(Version, Installed);
  if not Result and StrToVersion('{#UsesModelsVersion}', Inside) then
    Result := ComparePackedVersion(Installed, Inside) < 0;
end;

{ Puts the program in the list, under its AppId, so that an update writes the same and doubles
  nothing. Its place is after the record of the program in Windows, without which ainit Models
  strikes it out, and before the first start of ainit Models, which would otherwise find the models
  that an earlier uninstaller left and nobody to keep them for. Inno Setup calls this event right
  then, once it has written the record; CurStepChanged comes only after all of [Run]. }
<event('RegisterPreviousData')>
procedure UsesModelsRegister(PreviousDataKey: Integer);
begin
  RegWriteStringValue(HKCU, ModelsPrograms + '\{#UsesModelsAppId}', 'Uninstall', '{#UsesModelsAppId}_is1');
  RegWriteStringValue(HKCU, ModelsPrograms + '\{#UsesModelsAppId}', 'Name', CustomMessage('UsesModelsName'));
end;

{ Strikes the program out of the list, and those whose record Windows has no more: they were removed
  without their uninstallers. Whether somebody is left. }
function ModelsStillUsed: Boolean;
var
  Programs: TArrayOfString;
  Uninstall: String;
  I: Integer;
begin
  Result := False;
  RegDeleteKeyIncludingSubkeys(HKCU, ModelsPrograms + '\{#UsesModelsAppId}');
  if RegGetSubkeyNames(HKCU, ModelsPrograms, Programs) then
    for I := 0 to GetArrayLength(Programs) - 1 do
      if RegQueryStringValue(HKCU, ModelsPrograms + '\' + Programs[I], 'Uninstall', Uninstall) and
        (Uninstall <> '') and RegKeyExists(HKCU, UninstallRecords + Uninstall) then
        Result := True
      else
        RegDeleteKeyIncludingSubkeys(HKCU, ModelsPrograms + '\' + Programs[I]);
end;

{ Whether anything was downloaded: the program wrote how much, or wrote nothing and its store is
  there. }
function ModelsDownloaded: Boolean;
begin
  if RegValueExists(HKCU, ModelsKey, 'StoreBytes') then
    Result := ModelsBytes > 0
  else
    Result := DirExists(ModelsStore);
end;

{ Whether to erase the models: what the person answers, and "Yes" in a silent run. Who never turned
  on anything with a model isn't asked about models. }
function ErasesModels(Question: String): Boolean;
begin
  Result := UninstallSilent or not ModelsDownloaded or
    (MsgBox(FmtMessage(CustomMessage(Question), [CustomMessage('UsesModelsName')]) + ModelsTake,
      mbConfirmation, MB_YESNO) = IDYES);
end;

{ Runs the uninstaller of ainit Models, as Windows has it, and waits for it. If it fails, ainit
  Models stays in the list of apps of Windows, to be removed from there. The process started ends in
  the middle of its work, as every uninstaller of Inno Setup: a copy of it goes on erasing, and owns
  the mutex of the program's installers until it has done, for which two minutes are more than
  enough. }
procedure UninstallModels(Uninstaller, Data: String);
var
  Code, Waited: Integer;
begin
  if not Exec('>', Uninstaller + ' /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DATA=' + Data, '',
    SW_HIDE, ewWaitUntilTerminated, Code) then
    Log('The uninstaller of ainit Models doesn''t start: ' + SysErrorMessage(Code))
  else if Code <> 0 then
    Log('The uninstaller of ainit Models ended with code ' + IntToStr(Code) + '.')
  else
  begin
    Waited := 0;
    while CheckForMutexes('Local\ainit.models.setup') and (Waited < 480) do
    begin
      Sleep(250);
      Waited := Waited + 1;
    end;
  end;
end;

{ The program is gone, its files and its record, and the last of the programs takes ainit Models
  with it. Where ainit Models was removed before, by hand, and left its data, only they are asked
  about. Inno Setup calls this before the including script's own CurUninstallStepChanged. }
<event('CurUninstallStepChanged')>
procedure UsesModelsUninstalled(CurUninstallStep: TUninstallStep);
var
  Uninstaller: String;
begin
  if (CurUninstallStep <> usPostUninstall) or ModelsStillUsed then
    Exit;
  if RegQueryStringValue(HKCU, ModelsRecord, 'UninstallString', Uninstaller) then
  begin
    if ErasesModels('UsesModelsLast') then
      UninstallModels(Uninstaller, 'remove')
    else
      UninstallModels(Uninstaller, 'keep');
  end
  else
  begin
    if ErasesModels('UsesModelsLeft') then
      EraseModels;
    ForgetModels;
  end;
end;
#endif
