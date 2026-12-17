// Runs the menu progress tests (`--meter-test`), the folder-zip tests (`--zip-unit-test`), the data-safety
// decisions (SafetyTests), the network layer's pure parts, an open live doc (LiveTests) and "Upload to Cloud"
// (UploadTests) without Xcode or the app's sandbox, on scratch files only: see App/MeterTests.swift,
// App/ZipTests.swift, App/NetworkTests.swift, App/LiveTests.swift and App/UploadTests.swift.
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
print("== live docs")
let liveResult = LiveTests.run()
print("== upload to cloud")
let uploadResult = UploadTests.run()
exit(meterResult == 0 && zipResult == 0 && safetyResult == 0 && networkResult == 0 && liveResult == 0 && uploadResult == 0 ? 0 : 1)
