// Runs the menu progress tests (`--meter-test`), the folder-zip tests (`--zip-unit-test`) and the data-safety
// decisions (SafetyTests) without Xcode or the app's sandbox, on scratch files only: see App/MeterTests.swift and
// App/ZipTests.swift.
// (No top-level names like `zip` here: they would hide Swift's functions in the other files.)
import Foundation
print("== meter")
let meterResult = MeterTests.run()
print("== zip")
let zipResult = ZipTests.unit()
print("== safety")
let safetyResult = SafetyTests.run()
print("== network")
let networkResult = NetworkTests.run()
exit(meterResult == 0 && zipResult == 0 && safetyResult == 0 && networkResult == 0 ? 0 : 1)
