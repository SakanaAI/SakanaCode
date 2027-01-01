ObjC.import('AppKit');
function run() {
  var pb = $.NSPasteboard.generalPasteboard;
  var types = pb.types;
  if (types.isNil() || types.containsObject('public.file-url')) return;
  var png = pb.dataForType('public.png');
  if (png.isNil()) {
    var tiff = pb.dataForType('public.tiff');
    if (tiff.isNil()) return;
    png = $.NSBitmapImageRep.imageRepWithData(tiff).representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
  }
  if (!png.isNil()) $.NSFileHandle.fileHandleWithStandardOutput.writeData(png);
}
