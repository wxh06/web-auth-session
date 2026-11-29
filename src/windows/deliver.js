// The registered URL handler, run as
// `wscript.exe //B //E:jscript <dir>\deliver.js <url>`. It writes the URL,
// as UTF-16 with a byte order mark, into a new file in its own directory,
// where the waiting session picks it up. The file only gets its `.url`
// name once it is complete, so the session never reads half of one.
var fso = new ActiveXObject("Scripting.FileSystemObject");
var path = fso.GetParentFolderName(WScript.ScriptFullName) + "\\" + fso.GetTempName();
var file = fso.CreateTextFile(path, false, true);
file.Write(WScript.Arguments(0));
file.Close();
fso.MoveFile(path, path + ".url");
