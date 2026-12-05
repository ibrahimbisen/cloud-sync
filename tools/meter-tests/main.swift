// Runs the menu progress tests (`--meter-test`) and the folder-zip tests (`--zip-unit-test`) without Xcode or the
// app's sandbox, on scratch files only: see App/MeterTests.swift and App/ZipTests.swift.
import Foundation
print("== meter")
let meter = MeterTests.run()
print("== zip")
let zip = ZipTests.unit()
exit(meter == 0 && zip == 0 ? 0 : 1)
