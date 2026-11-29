; Near's setup (UTF-8 with BOM, for the translated messages). Built by Release.ps1, which passes the defines below:
;   AppVersion  the version from app\Cargo.toml
;   BundleDir   the release folder (Near.exe, NearService.exe, native DLLs, models, licenses)
;   UsbipSetup  the official usbip-win2 installer, checked against its pinned SHA-256
#ifndef AppVersion
  #error Build this with packaging\Release.ps1
#endif
#define UsbipName ExtractFileName(UsbipSetup)
#define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"
#define WebView2Url "https://go.microsoft.com/fwlink/p/?LinkId=2124703"

[Setup]
AppId={{3CF9F6CC-05C1-4346-8ACB-464F3436FDD5}
AppName=Near
AppVersion={#AppVersion}
AppVerName=Near {#AppVersion}
AppPublisher=Near
AppPublisherURL=https://github.com/jlbjulio/Near
AppSupportURL=https://github.com/jlbjulio/Near/issues
AppUpdatesURL=https://github.com/jlbjulio/Near/releases
VersionInfoVersion={#AppVersion}
DefaultDirName={autopf}\Near
DisableProgramGroupPage=yes
DisableWelcomePage=no
LicenseFile=..\LICENSE
InfoBeforeFile=setup-before-en.txt
PrivilegesRequired=admin
; x64 Windows only: usbip-win2's drivers are x64, so x64 emulation on ARM64 is not enough.
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.19041
SetupIconFile=..\assets\near.ico
UninstallDisplayIcon={app}\Near.exe
UninstallDisplayName=Near
WizardStyle=modern dynamic
WizardBackColor=#f3f5ef
WizardBackColorDynamicDark=#111917
WizardImageFile=..\assets\setup-side.png
WizardImageFileDynamicDark=..\assets\setup-side.png
WizardSmallImageFile=..\assets\setup-mark.png
WizardSmallImageFileDynamicDark=..\assets\setup-mark.png
ShowLanguageDialog=auto
LanguageDetectionMethod=uilanguage
; Near.exe is closed by PrepareToInstall; the service is stopped there too.
CloseApplications=no
Compression=lzma2/max
SolidCompression=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"; InfoBeforeFile: "setup-before-es.txt"
Name: "ar"; MessagesFile: "compiler:Languages\Arabic.isl"
Name: "hy"; MessagesFile: "compiler:Languages\Armenian.isl"
Name: "ptbr"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"; InfoBeforeFile: "setup-before-ptbr.txt"
Name: "bg"; MessagesFile: "compiler:Languages\Bulgarian.isl"
Name: "ca"; MessagesFile: "compiler:Languages\Catalan.isl"
Name: "co"; MessagesFile: "compiler:Languages\Corsican.isl"
Name: "cs"; MessagesFile: "compiler:Languages\Czech.isl"
Name: "da"; MessagesFile: "compiler:Languages\Danish.isl"
Name: "nl"; MessagesFile: "compiler:Languages\Dutch.isl"
Name: "fi"; MessagesFile: "compiler:Languages\Finnish.isl"
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"; InfoBeforeFile: "setup-before-fr.txt"
Name: "de"; MessagesFile: "compiler:Languages\German.isl"; InfoBeforeFile: "setup-before-de.txt"
Name: "he"; MessagesFile: "compiler:Languages\Hebrew.isl"
Name: "hu"; MessagesFile: "compiler:Languages\Hungarian.isl"
Name: "it"; MessagesFile: "compiler:Languages\Italian.isl"; InfoBeforeFile: "setup-before-it.txt"
Name: "ja"; MessagesFile: "compiler:Languages\Japanese.isl"; InfoBeforeFile: "setup-before-ja.txt"
Name: "ko"; MessagesFile: "compiler:Languages\Korean.isl"
Name: "no"; MessagesFile: "compiler:Languages\Norwegian.isl"
Name: "pl"; MessagesFile: "compiler:Languages\Polish.isl"
Name: "pt"; MessagesFile: "compiler:Languages\Portuguese.isl"
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"; InfoBeforeFile: "setup-before-ru.txt"
Name: "sk"; MessagesFile: "compiler:Languages\Slovak.isl"
Name: "sl"; MessagesFile: "compiler:Languages\Slovenian.isl"
Name: "sv"; MessagesFile: "compiler:Languages\Swedish.isl"
Name: "ta"; MessagesFile: "compiler:Languages\Tamil.isl"
Name: "th"; MessagesFile: "compiler:Languages\Thai.isl"
Name: "tr"; MessagesFile: "compiler:Languages\Turkish.isl"
Name: "uk"; MessagesFile: "compiler:Languages\Ukrainian.isl"

[CustomMessages]
; English is the fallback for every language below. %1/%2 are filled by the [Code] section; %n is a line break.
StartWithWindows=Start Near when I sign in to Windows
InstallingUsbip=Installing the usbip-win2 USB drivers...
StartingService=Starting the Near Bluetooth Service...
StopFailed=Near's service could not be stopped (code %1). Restart Windows and run this setup again.
UsbipCheckFailed=Setup could not check the usbip-win2 USB drivers (code %1). Restart Windows and run this setup again.
UsbipFailed=The usbip-win2 USB drivers could not be installed (code %1). Near needs them: install usbip-win2 from github.com/vadimgrn/usbip-win2 and Near picks it up on its own.
ServiceFailed=The Near Bluetooth Service could not be set up (code %1). Your Bluetooth adapter is back on Windows' own driver. Run this setup again to retry.
ServiceFailedRestart=The Near Bluetooth Service could not be set up (code %1). Restart Windows to get your Bluetooth adapter back, then run this setup again.
ServiceFailedStuck=The Near Bluetooth Service could not be set up (code %1), and your Bluetooth adapter could not be given back to Windows' own driver. Run "NearService.exe --restore-native" as administrator in %2, then run this setup again.
WebView2Missing=Near needs the Microsoft Edge WebView2 Runtime, which is not installed on this PC. Install it from %1, then run this setup again.%n%nOpen the download page now?
RestoreLater=Restart Windows to give your Bluetooth adapter back to Windows' own driver.
UninstallFailed=Near could not give your Bluetooth adapter back to Windows' own driver (code %1), so Near was not removed. Restart Windows and uninstall Near again.
RemoveSettings=Also remove your Near settings?%n%nChoose No to keep them in case you install Near again.
es.StartWithWindows=Abrir Near al iniciar sesión en Windows
es.InstallingUsbip=Instalando los controladores USB de usbip-win2...
es.StartingService=Iniciando el servicio de Bluetooth de Near...
es.StopFailed=No se pudo detener el servicio de Near (código %1). Reinicia Windows y vuelve a abrir este instalador.
es.UsbipCheckFailed=El instalador no pudo comprobar los controladores USB de usbip-win2 (código %1). Reinicia Windows y vuelve a abrir este instalador.
es.UsbipFailed=No se pudieron instalar los controladores USB de usbip-win2 (código %1). Near los necesita: instala usbip-win2 desde github.com/vadimgrn/usbip-win2 y Near lo detecta solo.
es.ServiceFailed=No se pudo configurar el servicio de Bluetooth de Near (código %1). Tu adaptador Bluetooth volvió al controlador propio de Windows. Vuelve a abrir este instalador para intentarlo de nuevo.
es.ServiceFailedRestart=No se pudo configurar el servicio de Bluetooth de Near (código %1). Reinicia Windows para recuperar tu adaptador Bluetooth y luego vuelve a abrir este instalador.
es.ServiceFailedStuck=No se pudo configurar el servicio de Bluetooth de Near (código %1) ni devolver tu adaptador Bluetooth al controlador propio de Windows. Ejecuta "NearService.exe --restore-native" como administrador en %2 y luego vuelve a abrir este instalador.
es.WebView2Missing=Near necesita Microsoft Edge WebView2 Runtime, que no está instalado en esta PC. Instálalo desde %1 y luego vuelve a abrir este instalador.%n%n¿Abrir ahora la página de descarga?
es.RestoreLater=Reinicia Windows para devolver tu adaptador Bluetooth al controlador propio de Windows.
es.UninstallFailed=Near no pudo devolver tu adaptador Bluetooth al controlador propio de Windows (código %1), así que no se desinstaló. Reinicia Windows y vuelve a desinstalar Near.
es.RemoveSettings=¿Quitar también tu configuración de Near?%n%nElige No para conservarla por si vuelves a instalar Near.
ar.StartWithWindows=تشغيل Near عند تسجيل الدخول إلى Windows
ar.InstallingUsbip=جارٍ تثبيت برامج تشغيل USB الخاصة بـ usbip-win2...
ar.StartingService=جارٍ تشغيل Near Bluetooth Service...
ar.StopFailed=تعذّر إيقاف خدمة Near (الرمز %1). أعد تشغيل Windows ثم شغّل برنامج الإعداد هذا مرة أخرى.
ar.UsbipCheckFailed=تعذّر على برنامج الإعداد التحقق من برامج تشغيل USB الخاصة بـ usbip-win2 (الرمز %1). أعد تشغيل Windows ثم شغّل برنامج الإعداد هذا مرة أخرى.
ar.UsbipFailed=تعذّر تثبيت برامج تشغيل USB الخاصة بـ usbip-win2 (الرمز %1). يحتاج Near إليها: ثبّت usbip-win2 من github.com/vadimgrn/usbip-win2 وسيكتشفه Near تلقائيًا.
ar.ServiceFailed=تعذّر إعداد Near Bluetooth Service (الرمز %1). عاد محوّل Bluetooth إلى برنامج تشغيل Windows الخاص به. شغّل برنامج الإعداد هذا مرة أخرى للمحاولة من جديد.
ar.ServiceFailedRestart=تعذّر إعداد Near Bluetooth Service (الرمز %1). أعد تشغيل Windows لاستعادة محوّل Bluetooth، ثم شغّل برنامج الإعداد هذا مرة أخرى.
ar.ServiceFailedStuck=تعذّر إعداد Near Bluetooth Service (الرمز %1)، وتعذّرت إعادة محوّل Bluetooth إلى برنامج تشغيل Windows الخاص به. شغّل "NearService.exe --restore-native" كمسؤول في %2، ثم شغّل برنامج الإعداد هذا مرة أخرى.
ar.WebView2Missing=يحتاج Near إلى Microsoft Edge WebView2 Runtime، وهو غير مثبّت على هذا الكمبيوتر. ثبّته من %1، ثم شغّل برنامج الإعداد هذا مرة أخرى.%n%nهل تريد فتح صفحة التنزيل الآن؟
ar.RestoreLater=أعد تشغيل Windows لإعادة محوّل Bluetooth إلى برنامج تشغيل Windows الخاص به.
ar.UninstallFailed=تعذّر على Near إعادة محوّل Bluetooth إلى برنامج تشغيل Windows الخاص به (الرمز %1)، لذلك لم تتم إزالة Near. أعد تشغيل Windows ثم أزل تثبيت Near مرة أخرى.
ar.RemoveSettings=هل تريد إزالة إعدادات Near أيضًا؟%n%nاختر "لا" للاحتفاظ بها في حال ثبّتّ Near مرة أخرى.
hy.StartWithWindows=Գործարկել Near-ը Windows մուտք գործելիս
hy.InstallingUsbip=Տեղադրվում են usbip-win2-ի USB դրայվերները...
hy.StartingService=Գործարկվում է Near Bluetooth Service-ը...
hy.StopFailed=Չհաջողվեց կանգնեցնել Near-ի ծառայությունը (կոդ %1)։ Վերագործարկեք Windows-ը և նորից գործարկեք այս տեղադրիչը։
hy.UsbipCheckFailed=Տեղադրիչը չկարողացավ ստուգել usbip-win2-ի USB դրայվերները (կոդ %1)։ Վերագործարկեք Windows-ը և նորից գործարկեք այս տեղադրիչը։
hy.UsbipFailed=Չհաջողվեց տեղադրել usbip-win2-ի USB դրայվերները (կոդ %1)։ Near-ին դրանք պետք են. տեղադրեք usbip-win2-ը github.com/vadimgrn/usbip-win2 կայքից, և Near-ն ինքը կգտնի այն։
hy.ServiceFailed=Չհաջողվեց կարգավորել Near Bluetooth Service-ը (կոդ %1)։ Ձեր Bluetooth ադապտերը կրկին օգտագործում է Windows-ի սեփական դրայվերը։ Նորից գործարկեք այս տեղադրիչը՝ կրկին փորձելու համար։
hy.ServiceFailedRestart=Չհաջողվեց կարգավորել Near Bluetooth Service-ը (կոդ %1)։ Վերագործարկեք Windows-ը՝ Bluetooth ադապտերը վերադարձնելու համար, ապա նորից գործարկեք այս տեղադրիչը։
hy.ServiceFailedStuck=Չհաջողվեց կարգավորել Near Bluetooth Service-ը (կոդ %1), և Bluetooth ադապտերը չհաջողվեց վերադարձնել Windows-ի սեփական դրայվերին։ Գործարկեք "NearService.exe --restore-native"-ը որպես ադմինիստրատոր %2 թղթապանակում, ապա նորից գործարկեք այս տեղադրիչը։
hy.WebView2Missing=Near-ին անհրաժեշտ է Microsoft Edge WebView2 Runtime-ը, որը տեղադրված չէ այս համակարգչում։ Տեղադրեք այն %1 հասցեից, ապա նորից գործարկեք այս տեղադրիչը։%n%nԲացե՞լ ներբեռնման էջը հիմա։
hy.RestoreLater=Վերագործարկեք Windows-ը՝ Bluetooth ադապտերը Windows-ի սեփական դրայվերին վերադարձնելու համար։
hy.UninstallFailed=Near-ը չկարողացավ Bluetooth ադապտերը վերադարձնել Windows-ի սեփական դրայվերին (կոդ %1), ուստի Near-ը չհեռացվեց։ Վերագործարկեք Windows-ը և նորից ապատեղադրեք Near-ը։
hy.RemoveSettings=Հեռացնե՞լ նաև Near-ի կարգավորումները։%n%nԸնտրեք «Ոչ»՝ դրանք պահելու համար, եթե նորից տեղադրեք Near-ը։
ptbr.StartWithWindows=Abrir o Near quando eu entrar no Windows
ptbr.InstallingUsbip=Instalando os drivers USB do usbip-win2...
ptbr.StartingService=Iniciando o Near Bluetooth Service...
ptbr.StopFailed=Não foi possível parar o serviço do Near (código %1). Reinicie o Windows e execute este instalador de novo.
ptbr.UsbipCheckFailed=O instalador não conseguiu verificar os drivers USB do usbip-win2 (código %1). Reinicie o Windows e execute este instalador de novo.
ptbr.UsbipFailed=Não foi possível instalar os drivers USB do usbip-win2 (código %1). O Near precisa deles: instale o usbip-win2 a partir de github.com/vadimgrn/usbip-win2 e o Near o detecta sozinho.
ptbr.ServiceFailed=Não foi possível configurar o Near Bluetooth Service (código %1). Seu adaptador Bluetooth voltou ao driver do próprio Windows. Execute este instalador de novo para tentar outra vez.
ptbr.ServiceFailedRestart=Não foi possível configurar o Near Bluetooth Service (código %1). Reinicie o Windows para recuperar seu adaptador Bluetooth e depois execute este instalador de novo.
ptbr.ServiceFailedStuck=Não foi possível configurar o Near Bluetooth Service (código %1) nem devolver seu adaptador Bluetooth ao driver do próprio Windows. Execute "NearService.exe --restore-native" como administrador em %2 e depois execute este instalador de novo.
ptbr.WebView2Missing=O Near precisa do Microsoft Edge WebView2 Runtime, que não está instalado neste PC. Instale-o a partir de %1 e depois execute este instalador de novo.%n%nAbrir a página de download agora?
ptbr.RestoreLater=Reinicie o Windows para devolver seu adaptador Bluetooth ao driver do próprio Windows.
ptbr.UninstallFailed=O Near não conseguiu devolver seu adaptador Bluetooth ao driver do próprio Windows (código %1), então ele não foi removido. Reinicie o Windows e desinstale o Near de novo.
ptbr.RemoveSettings=Remover também suas configurações do Near?%n%nEscolha Não para mantê-las caso instale o Near de novo.
bg.StartWithWindows=Стартиране на Near при влизане в Windows
bg.InstallingUsbip=Инсталиране на USB драйверите на usbip-win2...
bg.StartingService=Стартиране на Near Bluetooth Service...
bg.StopFailed=Услугата на Near не можа да бъде спряна (код %1). Рестартирайте Windows и стартирайте тази инсталация отново.
bg.UsbipCheckFailed=Инсталацията не можа да провери USB драйверите на usbip-win2 (код %1). Рестартирайте Windows и стартирайте тази инсталация отново.
bg.UsbipFailed=USB драйверите на usbip-win2 не можаха да бъдат инсталирани (код %1). Near се нуждае от тях: инсталирайте usbip-win2 от github.com/vadimgrn/usbip-win2 и Near ще го открие сам.
bg.ServiceFailed=Near Bluetooth Service не можа да бъде настроена (код %1). Вашият Bluetooth адаптер отново използва собствения драйвер на Windows. Стартирайте тази инсталация отново, за да опитате пак.
bg.ServiceFailedRestart=Near Bluetooth Service не можа да бъде настроена (код %1). Рестартирайте Windows, за да си върнете Bluetooth адаптера, и след това стартирайте тази инсталация отново.
bg.ServiceFailedStuck=Near Bluetooth Service не можа да бъде настроена (код %1), а вашият Bluetooth адаптер не можа да бъде върнат към собствения драйвер на Windows. Изпълнете "NearService.exe --restore-native" като администратор в %2 и след това стартирайте тази инсталация отново.
bg.WebView2Missing=Near се нуждае от Microsoft Edge WebView2 Runtime, който не е инсталиран на този компютър. Инсталирайте го от %1 и след това стартирайте тази инсталация отново.%n%nДа се отвори ли страницата за изтегляне сега?
bg.RestoreLater=Рестартирайте Windows, за да върнете Bluetooth адаптера към собствения драйвер на Windows.
bg.UninstallFailed=Near не можа да върне вашия Bluetooth адаптер към собствения драйвер на Windows (код %1), затова Near не беше премахнат. Рестартирайте Windows и деинсталирайте Near отново.
bg.RemoveSettings=Да се премахнат ли и настройките на Near?%n%nИзберете „Не“, за да ги запазите, ако инсталирате Near отново.
ca.StartWithWindows=Obre Near en iniciar la sessió a Windows
ca.InstallingUsbip=S'estan instal·lant els controladors USB d'usbip-win2...
ca.StartingService=S'està iniciant Near Bluetooth Service...
ca.StopFailed=No s'ha pogut aturar el servei de Near (codi %1). Reinicia Windows i torna a executar aquest instal·lador.
ca.UsbipCheckFailed=L'instal·lador no ha pogut comprovar els controladors USB d'usbip-win2 (codi %1). Reinicia Windows i torna a executar aquest instal·lador.
ca.UsbipFailed=No s'han pogut instal·lar els controladors USB d'usbip-win2 (codi %1). Near els necessita: instal·la usbip-win2 des de github.com/vadimgrn/usbip-win2 i Near el detectarà sol.
ca.ServiceFailed=No s'ha pogut configurar Near Bluetooth Service (codi %1). L'adaptador Bluetooth torna a fer servir el controlador de Windows. Torna a executar aquest instal·lador per tornar-ho a provar.
ca.ServiceFailedRestart=No s'ha pogut configurar Near Bluetooth Service (codi %1). Reinicia Windows per recuperar l'adaptador Bluetooth i després torna a executar aquest instal·lador.
ca.ServiceFailedStuck=No s'ha pogut configurar Near Bluetooth Service (codi %1) ni retornar l'adaptador Bluetooth al controlador de Windows. Executa "NearService.exe --restore-native" com a administrador a %2 i després torna a executar aquest instal·lador.
ca.WebView2Missing=Near necessita Microsoft Edge WebView2 Runtime, que no està instal·lat en aquest PC. Instal·la'l des de %1 i després torna a executar aquest instal·lador.%n%nVols obrir ara la pàgina de baixada?
ca.RestoreLater=Reinicia Windows per retornar l'adaptador Bluetooth al controlador de Windows.
ca.UninstallFailed=Near no ha pogut retornar l'adaptador Bluetooth al controlador de Windows (codi %1), així que no s'ha desinstal·lat. Reinicia Windows i torna a desinstal·lar Near.
ca.RemoveSettings=Vols suprimir també la configuració de Near?%n%nTria No per conservar-la per si tornes a instal·lar Near.
co.StartWithWindows=Lancià Near à l'apertura di a mo sessione Windows
co.InstallingUsbip=Installazione di i driver USB d'usbip-win2...
co.StartingService=Lanciu di Near Bluetooth Service...
co.StopFailed=Ùn hè micca statu pussibule di piantà u serviziu di Near (codice %1). Rilanciate Windows è eseguite torna stu prugramma d'installazione.
co.UsbipCheckFailed=U prugramma d'installazione ùn hà micca pussutu verificà i driver USB d'usbip-win2 (codice %1). Rilanciate Windows è eseguite torna stu prugramma d'installazione.
co.UsbipFailed=Ùn hè micca statu pussibule d'installà i driver USB d'usbip-win2 (codice %1). Near ne hà bisognu: installate usbip-win2 da github.com/vadimgrn/usbip-win2 è Near u truverà da per ellu.
co.ServiceFailed=Ùn hè micca statu pussibule di cunfigurà Near Bluetooth Service (codice %1). U vostru adattatore Bluetooth adopra torna u driver di Windows. Eseguite torna stu prugramma d'installazione per pruvà torna.
co.ServiceFailedRestart=Ùn hè micca statu pussibule di cunfigurà Near Bluetooth Service (codice %1). Rilanciate Windows per ricuperà u vostru adattatore Bluetooth, po eseguite torna stu prugramma d'installazione.
co.ServiceFailedStuck=Ùn hè micca statu pussibule di cunfigurà Near Bluetooth Service (codice %1) nè di rende u vostru adattatore Bluetooth à u driver di Windows. Eseguite "NearService.exe --restore-native" cum'è amministratore in %2, po eseguite torna stu prugramma d'installazione.
co.WebView2Missing=Near hà bisognu di Microsoft Edge WebView2 Runtime, chì ùn hè micca installatu nant'à stu PC. Installatelu da %1, po eseguite torna stu prugramma d'installazione.%n%nApre avà a pagina di scaricamentu?
co.RestoreLater=Rilanciate Windows per rende u vostru adattatore Bluetooth à u driver di Windows.
co.UninstallFailed=Near ùn hà micca pussutu rende u vostru adattatore Bluetooth à u driver di Windows (codice %1), allora ùn hè micca statu cacciatu. Rilanciate Windows è disinstallate torna Near.
co.RemoveSettings=Caccià dinò e vostre preferenze di Near?%n%nSciglite Innò per cunservalle s'è vo installate torna Near.
cs.StartWithWindows=Spouštět Near po přihlášení do Windows
cs.InstallingUsbip=Instalují se ovladače USB usbip-win2...
cs.StartingService=Spouští se Near Bluetooth Service...
cs.StopFailed=Službu Near se nepodařilo zastavit (kód %1). Restartujte Windows a spusťte tento instalační program znovu.
cs.UsbipCheckFailed=Instalační program nemohl zkontrolovat ovladače USB usbip-win2 (kód %1). Restartujte Windows a spusťte tento instalační program znovu.
cs.UsbipFailed=Ovladače USB usbip-win2 se nepodařilo nainstalovat (kód %1). Near je potřebuje: nainstalujte usbip-win2 z github.com/vadimgrn/usbip-win2 a Near ho najde sám.
cs.ServiceFailed=Near Bluetooth Service se nepodařilo nastavit (kód %1). Váš adaptér Bluetooth opět používá vlastní ovladač Windows. Spusťte tento instalační program znovu a zkuste to ještě jednou.
cs.ServiceFailedRestart=Near Bluetooth Service se nepodařilo nastavit (kód %1). Restartujte Windows, aby se váš adaptér Bluetooth vrátil, a pak spusťte tento instalační program znovu.
cs.ServiceFailedStuck=Near Bluetooth Service se nepodařilo nastavit (kód %1) a váš adaptér Bluetooth se nepodařilo vrátit vlastnímu ovladači Windows. Spusťte "NearService.exe --restore-native" jako správce v %2 a pak spusťte tento instalační program znovu.
cs.WebView2Missing=Near potřebuje Microsoft Edge WebView2 Runtime, který na tomto počítači není nainstalovaný. Nainstalujte ho z %1 a pak spusťte tento instalační program znovu.%n%nOtevřít teď stránku ke stažení?
cs.RestoreLater=Restartujte Windows, aby váš adaptér Bluetooth znovu používal vlastní ovladač Windows.
cs.UninstallFailed=Near nemohl vrátit váš adaptér Bluetooth vlastnímu ovladači Windows (kód %1), proto nebyl odebrán. Restartujte Windows a odinstalujte Near znovu.
cs.RemoveSettings=Odebrat také vaše nastavení Near?%n%nZvolte Ne, pokud si je chcete ponechat pro další instalaci Near.
da.StartWithWindows=Start Near, når jeg logger på Windows
da.InstallingUsbip=Installerer USB-driverne fra usbip-win2...
da.StartingService=Starter Near Bluetooth Service...
da.StopFailed=Near-tjenesten kunne ikke stoppes (kode %1). Genstart Windows, og kør installationsprogrammet igen.
da.UsbipCheckFailed=Installationsprogrammet kunne ikke kontrollere USB-driverne fra usbip-win2 (kode %1). Genstart Windows, og kør installationsprogrammet igen.
da.UsbipFailed=USB-driverne fra usbip-win2 kunne ikke installeres (kode %1). Near har brug for dem: Installer usbip-win2 fra github.com/vadimgrn/usbip-win2, så finder Near det selv.
da.ServiceFailed=Near Bluetooth Service kunne ikke konfigureres (kode %1). Din Bluetooth-adapter bruger igen Windows' egen driver. Kør installationsprogrammet igen for at prøve igen.
da.ServiceFailedRestart=Near Bluetooth Service kunne ikke konfigureres (kode %1). Genstart Windows for at få din Bluetooth-adapter tilbage, og kør derefter installationsprogrammet igen.
da.ServiceFailedStuck=Near Bluetooth Service kunne ikke konfigureres (kode %1), og din Bluetooth-adapter kunne ikke gives tilbage til Windows' egen driver. Kør "NearService.exe --restore-native" som administrator i %2, og kør derefter installationsprogrammet igen.
da.WebView2Missing=Near kræver Microsoft Edge WebView2 Runtime, som ikke er installeret på denne pc. Installer den fra %1, og kør derefter installationsprogrammet igen.%n%nVil du åbne downloadsiden nu?
da.RestoreLater=Genstart Windows for at give din Bluetooth-adapter tilbage til Windows' egen driver.
da.UninstallFailed=Near kunne ikke give din Bluetooth-adapter tilbage til Windows' egen driver (kode %1), så Near blev ikke fjernet. Genstart Windows, og afinstaller Near igen.
da.RemoveSettings=Vil du også fjerne dine Near-indstillinger?%n%nVælg Nej for at beholde dem, hvis du installerer Near igen.
nl.StartWithWindows=Near starten wanneer ik me aanmeld bij Windows
nl.InstallingUsbip=De USB-stuurprogramma's van usbip-win2 worden geïnstalleerd...
nl.StartingService=Near Bluetooth Service wordt gestart...
nl.StopFailed=De service van Near kon niet worden gestopt (code %1). Start Windows opnieuw op en voer deze installatie opnieuw uit.
nl.UsbipCheckFailed=De installatie kon de USB-stuurprogramma's van usbip-win2 niet controleren (code %1). Start Windows opnieuw op en voer deze installatie opnieuw uit.
nl.UsbipFailed=De USB-stuurprogramma's van usbip-win2 konden niet worden geïnstalleerd (code %1). Near heeft ze nodig: installeer usbip-win2 via github.com/vadimgrn/usbip-win2 en Near vindt het vanzelf.
nl.ServiceFailed=Near Bluetooth Service kon niet worden ingesteld (code %1). Je Bluetooth-adapter gebruikt weer het eigen stuurprogramma van Windows. Voer deze installatie opnieuw uit om het nog eens te proberen.
nl.ServiceFailedRestart=Near Bluetooth Service kon niet worden ingesteld (code %1). Start Windows opnieuw op om je Bluetooth-adapter terug te krijgen en voer daarna deze installatie opnieuw uit.
nl.ServiceFailedStuck=Near Bluetooth Service kon niet worden ingesteld (code %1) en je Bluetooth-adapter kon niet worden teruggegeven aan het eigen stuurprogramma van Windows. Voer "NearService.exe --restore-native" uit als administrator in %2 en voer daarna deze installatie opnieuw uit.
nl.WebView2Missing=Near heeft Microsoft Edge WebView2 Runtime nodig, dat niet op deze pc is geïnstalleerd. Installeer het via %1 en voer daarna deze installatie opnieuw uit.%n%nDe downloadpagina nu openen?
nl.RestoreLater=Start Windows opnieuw op om je Bluetooth-adapter terug te geven aan het eigen stuurprogramma van Windows.
nl.UninstallFailed=Near kon je Bluetooth-adapter niet teruggeven aan het eigen stuurprogramma van Windows (code %1), dus Near is niet verwijderd. Start Windows opnieuw op en verwijder Near nogmaals.
nl.RemoveSettings=Ook je Near-instellingen verwijderen?%n%nKies Nee om ze te bewaren voor als je Near opnieuw installeert.
fi.StartWithWindows=Käynnistä Near, kun kirjaudun Windowsiin
fi.InstallingUsbip=Asennetaan usbip-win2:n USB-ajureita...
fi.StartingService=Käynnistetään Near Bluetooth Service...
fi.StopFailed=Nearin palvelua ei voitu pysäyttää (koodi %1). Käynnistä Windows uudelleen ja suorita tämä asennus uudelleen.
fi.UsbipCheckFailed=Asennus ei voinut tarkistaa usbip-win2:n USB-ajureita (koodi %1). Käynnistä Windows uudelleen ja suorita tämä asennus uudelleen.
fi.UsbipFailed=usbip-win2:n USB-ajureita ei voitu asentaa (koodi %1). Near tarvitsee ne: asenna usbip-win2 osoitteesta github.com/vadimgrn/usbip-win2, niin Near löytää sen itse.
fi.ServiceFailed=Near Bluetooth Servicen määrittäminen epäonnistui (koodi %1). Bluetooth-sovittimesi käyttää taas Windowsin omaa ajuria. Yritä uudelleen suorittamalla tämä asennus uudelleen.
fi.ServiceFailedRestart=Near Bluetooth Servicen määrittäminen epäonnistui (koodi %1). Saat Bluetooth-sovittimesi takaisin käynnistämällä Windowsin uudelleen. Suorita sen jälkeen tämä asennus uudelleen.
fi.ServiceFailedStuck=Near Bluetooth Servicen määrittäminen epäonnistui (koodi %1), eikä Bluetooth-sovitinta voitu palauttaa Windowsin omalle ajurille. Suorita "NearService.exe --restore-native" järjestelmänvalvojana kansiossa %2 ja suorita sitten tämä asennus uudelleen.
fi.WebView2Missing=Near tarvitsee Microsoft Edge WebView2 Runtimen, jota ei ole asennettu tähän tietokoneeseen. Asenna se osoitteesta %1 ja suorita sitten tämä asennus uudelleen.%n%nAvataanko lataussivu nyt?
fi.RestoreLater=Käynnistä Windows uudelleen, jotta Bluetooth-sovitin palaa Windowsin omalle ajurille.
fi.UninstallFailed=Near ei voinut palauttaa Bluetooth-sovitinta Windowsin omalle ajurille (koodi %1), joten Nearia ei poistettu. Käynnistä Windows uudelleen ja poista Near uudelleen.
fi.RemoveSettings=Poistetaanko myös Nearin asetukset?%n%nValitse Ei, jos haluat säilyttää ne siltä varalta, että asennat Nearin uudelleen.
fr.StartWithWindows=Démarrer Near à l'ouverture de ma session Windows
fr.InstallingUsbip=Installation des pilotes USB usbip-win2...
fr.StartingService=Démarrage de Near Bluetooth Service...
fr.StopFailed=Le service de Near n'a pas pu être arrêté (code %1). Redémarrez Windows et relancez ce programme d'installation.
fr.UsbipCheckFailed=Le programme d'installation n'a pas pu vérifier les pilotes USB usbip-win2 (code %1). Redémarrez Windows et relancez ce programme d'installation.
fr.UsbipFailed=Les pilotes USB usbip-win2 n'ont pas pu être installés (code %1). Near en a besoin : installez usbip-win2 depuis github.com/vadimgrn/usbip-win2 et Near le détectera tout seul.
fr.ServiceFailed=Near Bluetooth Service n'a pas pu être configuré (code %1). Votre adaptateur Bluetooth utilise de nouveau le pilote de Windows. Relancez ce programme d'installation pour réessayer.
fr.ServiceFailedRestart=Near Bluetooth Service n'a pas pu être configuré (code %1). Redémarrez Windows pour récupérer votre adaptateur Bluetooth, puis relancez ce programme d'installation.
fr.ServiceFailedStuck=Near Bluetooth Service n'a pas pu être configuré (code %1) et votre adaptateur Bluetooth n'a pas pu être rendu au pilote de Windows. Exécutez « NearService.exe --restore-native » en tant qu'administrateur dans %2, puis relancez ce programme d'installation.
fr.WebView2Missing=Near a besoin de Microsoft Edge WebView2 Runtime, qui n'est pas installé sur ce PC. Installez-le depuis %1, puis relancez ce programme d'installation.%n%nOuvrir la page de téléchargement maintenant ?
fr.RestoreLater=Redémarrez Windows pour rendre votre adaptateur Bluetooth au pilote de Windows.
fr.UninstallFailed=Near n'a pas pu rendre votre adaptateur Bluetooth au pilote de Windows (code %1) : Near n'a donc pas été désinstallé. Redémarrez Windows et désinstallez Near de nouveau.
fr.RemoveSettings=Supprimer aussi vos réglages de Near ?%n%nChoisissez Non pour les garder si vous réinstallez Near.
de.StartWithWindows=Near bei der Anmeldung in Windows starten
de.InstallingUsbip=Die USB-Treiber von usbip-win2 werden installiert...
de.StartingService=Near Bluetooth Service wird gestartet...
de.StopFailed=Der Dienst von Near konnte nicht beendet werden (Code %1). Starten Sie Windows neu und führen Sie dieses Setup erneut aus.
de.UsbipCheckFailed=Das Setup konnte die USB-Treiber von usbip-win2 nicht prüfen (Code %1). Starten Sie Windows neu und führen Sie dieses Setup erneut aus.
de.UsbipFailed=Die USB-Treiber von usbip-win2 konnten nicht installiert werden (Code %1). Near braucht sie: Installieren Sie usbip-win2 von github.com/vadimgrn/usbip-win2, Near erkennt es dann von selbst.
de.ServiceFailed=Near Bluetooth Service konnte nicht eingerichtet werden (Code %1). Ihr Bluetooth-Adapter nutzt wieder den Windows-eigenen Treiber. Führen Sie dieses Setup erneut aus, um es noch einmal zu versuchen.
de.ServiceFailedRestart=Near Bluetooth Service konnte nicht eingerichtet werden (Code %1). Starten Sie Windows neu, um Ihren Bluetooth-Adapter zurückzubekommen, und führen Sie dann dieses Setup erneut aus.
de.ServiceFailedStuck=Near Bluetooth Service konnte nicht eingerichtet werden (Code %1), und Ihr Bluetooth-Adapter konnte nicht an den Windows-eigenen Treiber zurückgegeben werden. Führen Sie "NearService.exe --restore-native" als Administrator in %2 aus und danach dieses Setup erneut.
de.WebView2Missing=Near benötigt die Microsoft Edge WebView2 Runtime, die auf diesem PC nicht installiert ist. Installieren Sie sie von %1 und führen Sie dann dieses Setup erneut aus.%n%nDownloadseite jetzt öffnen?
de.RestoreLater=Starten Sie Windows neu, damit Ihr Bluetooth-Adapter wieder den Windows-eigenen Treiber nutzt.
de.UninstallFailed=Near konnte Ihren Bluetooth-Adapter nicht an den Windows-eigenen Treiber zurückgeben (Code %1), daher wurde Near nicht entfernt. Starten Sie Windows neu und deinstallieren Sie Near erneut.
de.RemoveSettings=Auch Ihre Near-Einstellungen entfernen?%n%nWählen Sie Nein, um sie für eine spätere Installation zu behalten.
he.StartWithWindows=הפעל את Near כשאני נכנס ל-Windows
he.InstallingUsbip=מתקין את מנהלי ההתקן USB של usbip-win2...
he.StartingService=מפעיל את Near Bluetooth Service...
he.StopFailed=לא ניתן היה לעצור את השירות של Near (קוד %1). הפעל מחדש את Windows והרץ שוב את תוכנית ההתקנה.
he.UsbipCheckFailed=תוכנית ההתקנה לא הצליחה לבדוק את מנהלי ההתקן USB של usbip-win2 (קוד %1). הפעל מחדש את Windows והרץ שוב את תוכנית ההתקנה.
he.UsbipFailed=לא ניתן היה להתקין את מנהלי ההתקן USB של usbip-win2 (קוד %1). Near זקוק להם: התקן את usbip-win2 מ-github.com/vadimgrn/usbip-win2 ו-Near יזהה אותו בעצמו.
he.ServiceFailed=לא ניתן היה להגדיר את Near Bluetooth Service (קוד %1). מתאם ה-Bluetooth שלך חזר למנהל ההתקן של Windows. הרץ שוב את תוכנית ההתקנה כדי לנסות שוב.
he.ServiceFailedRestart=לא ניתן היה להגדיר את Near Bluetooth Service (קוד %1). הפעל מחדש את Windows כדי לקבל בחזרה את מתאם ה-Bluetooth, ואז הרץ שוב את תוכנית ההתקנה.
he.ServiceFailedStuck=לא ניתן היה להגדיר את Near Bluetooth Service (קוד %1) וגם לא להחזיר את מתאם ה-Bluetooth למנהל ההתקן של Windows. הרץ את "NearService.exe --restore-native" כמנהל מערכת בתיקייה %2, ואז הרץ שוב את תוכנית ההתקנה.
he.WebView2Missing=Near זקוק ל-Microsoft Edge WebView2 Runtime, שאינו מותקן במחשב זה. התקן אותו מ-%1, ואז הרץ שוב את תוכנית ההתקנה.%n%nלפתוח עכשיו את דף ההורדה?
he.RestoreLater=הפעל מחדש את Windows כדי להחזיר את מתאם ה-Bluetooth למנהל ההתקן של Windows.
he.UninstallFailed=Near לא הצליח להחזיר את מתאם ה-Bluetooth למנהל ההתקן של Windows (קוד %1), ולכן Near לא הוסר. הפעל מחדש את Windows והסר את Near שוב.
he.RemoveSettings=להסיר גם את ההגדרות של Near?%n%nבחר "לא" כדי לשמור אותן למקרה שתתקין את Near שוב.
hu.StartWithWindows=A Near indítása a Windowsba való bejelentkezéskor
hu.InstallingUsbip=Az usbip-win2 USB-illesztőprogramjainak telepítése...
hu.StartingService=A Near Bluetooth Service indítása...
hu.StopFailed=A Near szolgáltatását nem sikerült leállítani (kód: %1). Indítsa újra a Windowst, és futtassa újra ezt a telepítőt.
hu.UsbipCheckFailed=A telepítő nem tudta ellenőrizni az usbip-win2 USB-illesztőprogramjait (kód: %1). Indítsa újra a Windowst, és futtassa újra ezt a telepítőt.
hu.UsbipFailed=Az usbip-win2 USB-illesztőprogramjait nem sikerült telepíteni (kód: %1). A Near-nek szüksége van rájuk: telepítse az usbip-win2-t a github.com/vadimgrn/usbip-win2 oldalról, és a Near magától észleli.
hu.ServiceFailed=A Near Bluetooth Service beállítása nem sikerült (kód: %1). A Bluetooth-adapter ismét a Windows saját illesztőprogramját használja. Futtassa újra ezt a telepítőt az újbóli próbálkozáshoz.
hu.ServiceFailedRestart=A Near Bluetooth Service beállítása nem sikerült (kód: %1). Indítsa újra a Windowst, hogy visszakapja a Bluetooth-adaptert, majd futtassa újra ezt a telepítőt.
hu.ServiceFailedStuck=A Near Bluetooth Service beállítása nem sikerült (kód: %1), és a Bluetooth-adaptert sem sikerült visszaadni a Windows saját illesztőprogramjának. Futtassa a "NearService.exe --restore-native" parancsot rendszergazdaként a(z) %2 mappában, majd futtassa újra ezt a telepítőt.
hu.WebView2Missing=A Near működéséhez szükség van a Microsoft Edge WebView2 Runtime-ra, amely nincs telepítve ezen a gépen. Telepítse innen: %1, majd futtassa újra ezt a telepítőt.%n%nMegnyitja most a letöltési oldalt?
hu.RestoreLater=Indítsa újra a Windowst, hogy a Bluetooth-adapter visszakerüljön a Windows saját illesztőprogramjához.
hu.UninstallFailed=A Near nem tudta visszaadni a Bluetooth-adaptert a Windows saját illesztőprogramjának (kód: %1), ezért a Near nem lett eltávolítva. Indítsa újra a Windowst, és távolítsa el újra a Near-t.
hu.RemoveSettings=A Near beállításait is eltávolítja?%n%nVálassza a Nem lehetőséget, ha meg szeretné tartani őket a Near újratelepítéséhez.
it.StartWithWindows=Avvia Near all'accesso a Windows
it.InstallingUsbip=Installazione dei driver USB di usbip-win2...
it.StartingService=Avvio di Near Bluetooth Service...
it.StopFailed=Impossibile arrestare il servizio di Near (codice %1). Riavvia Windows ed esegui di nuovo questa installazione.
it.UsbipCheckFailed=L'installazione non è riuscita a controllare i driver USB di usbip-win2 (codice %1). Riavvia Windows ed esegui di nuovo questa installazione.
it.UsbipFailed=Impossibile installare i driver USB di usbip-win2 (codice %1). Near ne ha bisogno: installa usbip-win2 da github.com/vadimgrn/usbip-win2 e Near lo rileverà da solo.
it.ServiceFailed=Impossibile configurare Near Bluetooth Service (codice %1). L'adattatore Bluetooth è tornato al driver di Windows. Esegui di nuovo questa installazione per riprovare.
it.ServiceFailedRestart=Impossibile configurare Near Bluetooth Service (codice %1). Riavvia Windows per riavere l'adattatore Bluetooth, poi esegui di nuovo questa installazione.
it.ServiceFailedStuck=Impossibile configurare Near Bluetooth Service (codice %1) e restituire l'adattatore Bluetooth al driver di Windows. Esegui "NearService.exe --restore-native" come amministratore in %2, poi esegui di nuovo questa installazione.
it.WebView2Missing=Near richiede Microsoft Edge WebView2 Runtime, che non è installato su questo PC. Installalo da %1, poi esegui di nuovo questa installazione.%n%nAprire ora la pagina di download?
it.RestoreLater=Riavvia Windows per restituire l'adattatore Bluetooth al driver di Windows.
it.UninstallFailed=Near non è riuscito a restituire l'adattatore Bluetooth al driver di Windows (codice %1), quindi non è stato rimosso. Riavvia Windows e disinstalla di nuovo Near.
it.RemoveSettings=Rimuovere anche le impostazioni di Near?%n%nScegli No per conservarle nel caso tu reinstalli Near.
ja.StartWithWindows=Windows へのサインイン時に Near を起動する
ja.InstallingUsbip=usbip-win2 の USB ドライバーをインストールしています...
ja.StartingService=Near Bluetooth Service を開始しています...
ja.StopFailed=Near のサービスを停止できませんでした (コード %1)。Windows を再起動してから、このセットアップをもう一度実行してください。
ja.UsbipCheckFailed=usbip-win2 の USB ドライバーを確認できませんでした (コード %1)。Windows を再起動してから、このセットアップをもう一度実行してください。
ja.UsbipFailed=usbip-win2 の USB ドライバーをインストールできませんでした (コード %1)。Near にはこのドライバーが必要です。github.com/vadimgrn/usbip-win2 から usbip-win2 をインストールすると、Near が自動的に検出します。
ja.ServiceFailed=Near Bluetooth Service をセットアップできませんでした (コード %1)。Bluetooth アダプターは Windows 標準のドライバーに戻りました。もう一度試すには、このセットアップを再度実行してください。
ja.ServiceFailedRestart=Near Bluetooth Service をセットアップできませんでした (コード %1)。Windows を再起動して Bluetooth アダプターを元に戻してから、このセットアップをもう一度実行してください。
ja.ServiceFailedStuck=Near Bluetooth Service をセットアップできず (コード %1)、Bluetooth アダプターを Windows 標準のドライバーに戻すこともできませんでした。%2 で "NearService.exe --restore-native" を管理者として実行してから、このセットアップをもう一度実行してください。
ja.WebView2Missing=Near には Microsoft Edge WebView2 Runtime が必要ですが、この PC にはインストールされていません。%1 からインストールしてから、このセットアップをもう一度実行してください。%n%n今すぐダウンロード ページを開きますか?
ja.RestoreLater=Bluetooth アダプターを Windows 標準のドライバーに戻すには、Windows を再起動してください。
ja.UninstallFailed=Bluetooth アダプターを Windows 標準のドライバーに戻せなかったため (コード %1)、Near は削除されていません。Windows を再起動してから、もう一度 Near をアンインストールしてください。
ja.RemoveSettings=Near の設定も削除しますか?%n%nNear を再インストールするときのために残しておく場合は [いいえ] を選んでください。
ko.StartWithWindows=Windows에 로그인할 때 Near 시작
ko.InstallingUsbip=usbip-win2 USB 드라이버를 설치하는 중...
ko.StartingService=Near Bluetooth Service를 시작하는 중...
ko.StopFailed=Near 서비스를 중지할 수 없습니다(코드 %1). Windows를 다시 시작한 후 이 설치 프로그램을 다시 실행하세요.
ko.UsbipCheckFailed=설치 프로그램이 usbip-win2 USB 드라이버를 확인할 수 없습니다(코드 %1). Windows를 다시 시작한 후 이 설치 프로그램을 다시 실행하세요.
ko.UsbipFailed=usbip-win2 USB 드라이버를 설치할 수 없습니다(코드 %1). Near에는 이 드라이버가 필요합니다. github.com/vadimgrn/usbip-win2에서 usbip-win2를 설치하면 Near가 자동으로 인식합니다.
ko.ServiceFailed=Near Bluetooth Service를 설정할 수 없습니다(코드 %1). Bluetooth 어댑터가 Windows 기본 드라이버로 돌아갔습니다. 다시 시도하려면 이 설치 프로그램을 다시 실행하세요.
ko.ServiceFailedRestart=Near Bluetooth Service를 설정할 수 없습니다(코드 %1). Windows를 다시 시작해 Bluetooth 어댑터를 되돌린 후 이 설치 프로그램을 다시 실행하세요.
ko.ServiceFailedStuck=Near Bluetooth Service를 설정할 수 없고(코드 %1) Bluetooth 어댑터를 Windows 기본 드라이버로 되돌리지도 못했습니다. %2에서 "NearService.exe --restore-native"를 관리자 권한으로 실행한 후 이 설치 프로그램을 다시 실행하세요.
ko.WebView2Missing=Near에는 Microsoft Edge WebView2 Runtime이 필요하지만 이 PC에 설치되어 있지 않습니다. %1에서 설치한 후 이 설치 프로그램을 다시 실행하세요.%n%n지금 다운로드 페이지를 여시겠습니까?
ko.RestoreLater=Bluetooth 어댑터를 Windows 기본 드라이버로 되돌리려면 Windows를 다시 시작하세요.
ko.UninstallFailed=Near가 Bluetooth 어댑터를 Windows 기본 드라이버로 되돌리지 못해(코드 %1) 제거되지 않았습니다. Windows를 다시 시작한 후 Near를 다시 제거하세요.
ko.RemoveSettings=Near 설정도 삭제하시겠습니까?%n%nNear를 다시 설치할 때를 위해 보관하려면 [아니요]를 선택하세요.
no.StartWithWindows=Start Near når jeg logger på Windows
no.InstallingUsbip=Installerer USB-driverne fra usbip-win2...
no.StartingService=Starter Near Bluetooth Service...
no.StopFailed=Near-tjenesten kunne ikke stoppes (kode %1). Start Windows på nytt, og kjør installasjonsprogrammet igjen.
no.UsbipCheckFailed=Installasjonsprogrammet kunne ikke kontrollere USB-driverne fra usbip-win2 (kode %1). Start Windows på nytt, og kjør installasjonsprogrammet igjen.
no.UsbipFailed=USB-driverne fra usbip-win2 kunne ikke installeres (kode %1). Near trenger dem: Installer usbip-win2 fra github.com/vadimgrn/usbip-win2, så finner Near det selv.
no.ServiceFailed=Near Bluetooth Service kunne ikke konfigureres (kode %1). Bluetooth-adapteren din bruker igjen Windows' egen driver. Kjør installasjonsprogrammet igjen for å prøve på nytt.
no.ServiceFailedRestart=Near Bluetooth Service kunne ikke konfigureres (kode %1). Start Windows på nytt for å få tilbake Bluetooth-adapteren, og kjør deretter installasjonsprogrammet igjen.
no.ServiceFailedStuck=Near Bluetooth Service kunne ikke konfigureres (kode %1), og Bluetooth-adapteren kunne ikke gis tilbake til Windows' egen driver. Kjør "NearService.exe --restore-native" som administrator i %2, og kjør deretter installasjonsprogrammet igjen.
no.WebView2Missing=Near trenger Microsoft Edge WebView2 Runtime, som ikke er installert på denne PC-en. Installer den fra %1, og kjør deretter installasjonsprogrammet igjen.%n%nVil du åpne nedlastingssiden nå?
no.RestoreLater=Start Windows på nytt for å gi Bluetooth-adapteren tilbake til Windows' egen driver.
no.UninstallFailed=Near kunne ikke gi Bluetooth-adapteren tilbake til Windows' egen driver (kode %1), så Near ble ikke fjernet. Start Windows på nytt, og avinstaller Near igjen.
no.RemoveSettings=Vil du også fjerne Near-innstillingene dine?%n%nVelg Nei for å beholde dem i tilfelle du installerer Near igjen.
pl.StartWithWindows=Uruchamiaj Near po zalogowaniu do Windows
pl.InstallingUsbip=Instalowanie sterowników USB usbip-win2...
pl.StartingService=Uruchamianie usługi Near Bluetooth Service...
pl.StopFailed=Nie udało się zatrzymać usługi Near (kod %1). Uruchom ponownie Windows i jeszcze raz uruchom ten instalator.
pl.UsbipCheckFailed=Instalator nie mógł sprawdzić sterowników USB usbip-win2 (kod %1). Uruchom ponownie Windows i jeszcze raz uruchom ten instalator.
pl.UsbipFailed=Nie udało się zainstalować sterowników USB usbip-win2 (kod %1). Near ich potrzebuje: zainstaluj usbip-win2 z github.com/vadimgrn/usbip-win2, a Near sam go wykryje.
pl.ServiceFailed=Nie udało się skonfigurować usługi Near Bluetooth Service (kod %1). Twoja karta Bluetooth znów używa sterownika Windows. Uruchom ten instalator ponownie, aby spróbować jeszcze raz.
pl.ServiceFailedRestart=Nie udało się skonfigurować usługi Near Bluetooth Service (kod %1). Uruchom ponownie Windows, aby odzyskać kartę Bluetooth, a potem jeszcze raz uruchom ten instalator.
pl.ServiceFailedStuck=Nie udało się skonfigurować usługi Near Bluetooth Service (kod %1) ani przywrócić karcie Bluetooth sterownika Windows. Uruchom "NearService.exe --restore-native" jako administrator w %2, a potem jeszcze raz uruchom ten instalator.
pl.WebView2Missing=Near wymaga środowiska Microsoft Edge WebView2 Runtime, które nie jest zainstalowane na tym komputerze. Zainstaluj je z %1, a potem jeszcze raz uruchom ten instalator.%n%nOtworzyć teraz stronę pobierania?
pl.RestoreLater=Uruchom ponownie Windows, aby karta Bluetooth wróciła do sterownika Windows.
pl.UninstallFailed=Near nie mógł przywrócić karcie Bluetooth sterownika Windows (kod %1), więc nie został usunięty. Uruchom ponownie Windows i jeszcze raz odinstaluj Near.
pl.RemoveSettings=Usunąć także ustawienia Near?%n%nWybierz Nie, aby je zachować na wypadek ponownej instalacji Near.
pt.StartWithWindows=Iniciar o Near quando eu iniciar sessão no Windows
pt.InstallingUsbip=A instalar os controladores USB do usbip-win2...
pt.StartingService=A iniciar o Near Bluetooth Service...
pt.StopFailed=Não foi possível parar o serviço do Near (código %1). Reinicie o Windows e execute novamente este instalador.
pt.UsbipCheckFailed=O instalador não conseguiu verificar os controladores USB do usbip-win2 (código %1). Reinicie o Windows e execute novamente este instalador.
pt.UsbipFailed=Não foi possível instalar os controladores USB do usbip-win2 (código %1). O Near precisa deles: instale o usbip-win2 a partir de github.com/vadimgrn/usbip-win2 e o Near deteta-o sozinho.
pt.ServiceFailed=Não foi possível configurar o Near Bluetooth Service (código %1). O seu adaptador Bluetooth voltou ao controlador do próprio Windows. Execute novamente este instalador para tentar outra vez.
pt.ServiceFailedRestart=Não foi possível configurar o Near Bluetooth Service (código %1). Reinicie o Windows para recuperar o seu adaptador Bluetooth e depois execute novamente este instalador.
pt.ServiceFailedStuck=Não foi possível configurar o Near Bluetooth Service (código %1) nem devolver o seu adaptador Bluetooth ao controlador do próprio Windows. Execute "NearService.exe --restore-native" como administrador em %2 e depois execute novamente este instalador.
pt.WebView2Missing=O Near precisa do Microsoft Edge WebView2 Runtime, que não está instalado neste PC. Instale-o a partir de %1 e depois execute novamente este instalador.%n%nAbrir agora a página de transferência?
pt.RestoreLater=Reinicie o Windows para devolver o seu adaptador Bluetooth ao controlador do próprio Windows.
pt.UninstallFailed=O Near não conseguiu devolver o seu adaptador Bluetooth ao controlador do próprio Windows (código %1), por isso não foi removido. Reinicie o Windows e desinstale novamente o Near.
pt.RemoveSettings=Remover também as suas definições do Near?%n%nEscolha Não para as manter caso volte a instalar o Near.
ru.StartWithWindows=Запускать Near при входе в Windows
ru.InstallingUsbip=Установка USB-драйверов usbip-win2...
ru.StartingService=Запуск службы Near Bluetooth Service...
ru.StopFailed=Не удалось остановить службу Near (код %1). Перезагрузите Windows и снова запустите эту программу установки.
ru.UsbipCheckFailed=Программе установки не удалось проверить USB-драйверы usbip-win2 (код %1). Перезагрузите Windows и снова запустите эту программу установки.
ru.UsbipFailed=Не удалось установить USB-драйверы usbip-win2 (код %1). Они нужны Near: установите usbip-win2 с github.com/vadimgrn/usbip-win2, и Near сам его обнаружит.
ru.ServiceFailed=Не удалось настроить службу Near Bluetooth Service (код %1). Ваш Bluetooth-адаптер снова работает со стандартным драйвером Windows. Запустите эту программу установки ещё раз, чтобы повторить попытку.
ru.ServiceFailedRestart=Не удалось настроить службу Near Bluetooth Service (код %1). Перезагрузите Windows, чтобы вернуть Bluetooth-адаптер, а затем снова запустите эту программу установки.
ru.ServiceFailedStuck=Не удалось настроить службу Near Bluetooth Service (код %1) и вернуть Bluetooth-адаптер стандартному драйверу Windows. Запустите "NearService.exe --restore-native" от имени администратора в папке %2, а затем снова запустите эту программу установки.
ru.WebView2Missing=Для Near нужна среда Microsoft Edge WebView2 Runtime, которая не установлена на этом компьютере. Установите её с %1, а затем снова запустите эту программу установки.%n%nОткрыть страницу загрузки сейчас?
ru.RestoreLater=Перезагрузите Windows, чтобы вернуть Bluetooth-адаптер стандартному драйверу Windows.
ru.UninstallFailed=Near не удалось вернуть Bluetooth-адаптер стандартному драйверу Windows (код %1), поэтому Near не удалён. Перезагрузите Windows и снова удалите Near.
ru.RemoveSettings=Удалить также настройки Near?%n%nВыберите «Нет», чтобы сохранить их на случай повторной установки Near.
sk.StartWithWindows=Spúšťať Near po prihlásení do Windows
sk.InstallingUsbip=Inštalujú sa ovládače USB usbip-win2...
sk.StartingService=Spúšťa sa Near Bluetooth Service...
sk.StopFailed=Službu Near sa nepodarilo zastaviť (kód %1). Reštartujte Windows a spustite tento inštalátor znova.
sk.UsbipCheckFailed=Inštalátor nemohol skontrolovať ovládače USB usbip-win2 (kód %1). Reštartujte Windows a spustite tento inštalátor znova.
sk.UsbipFailed=Ovládače USB usbip-win2 sa nepodarilo nainštalovať (kód %1). Near ich potrebuje: nainštalujte usbip-win2 z github.com/vadimgrn/usbip-win2 a Near ho nájde sám.
sk.ServiceFailed=Near Bluetooth Service sa nepodarilo nastaviť (kód %1). Váš adaptér Bluetooth opäť používa vlastný ovládač Windows. Spustite tento inštalátor znova a skúste to ešte raz.
sk.ServiceFailedRestart=Near Bluetooth Service sa nepodarilo nastaviť (kód %1). Reštartujte Windows, aby sa váš adaptér Bluetooth vrátil, a potom spustite tento inštalátor znova.
sk.ServiceFailedStuck=Near Bluetooth Service sa nepodarilo nastaviť (kód %1) a váš adaptér Bluetooth sa nepodarilo vrátiť vlastnému ovládaču Windows. Spustite "NearService.exe --restore-native" ako správca v %2 a potom spustite tento inštalátor znova.
sk.WebView2Missing=Near potrebuje Microsoft Edge WebView2 Runtime, ktorý v tomto počítači nie je nainštalovaný. Nainštalujte ho z %1 a potom spustite tento inštalátor znova.%n%nOtvoriť teraz stránku na stiahnutie?
sk.RestoreLater=Reštartujte Windows, aby váš adaptér Bluetooth znova používal vlastný ovládač Windows.
sk.UninstallFailed=Near nemohol vrátiť váš adaptér Bluetooth vlastnému ovládaču Windows (kód %1), preto nebol odstránený. Reštartujte Windows a odinštalujte Near znova.
sk.RemoveSettings=Odstrániť aj vaše nastavenia Near?%n%nZvoľte Nie, ak si ich chcete ponechať pre ďalšiu inštaláciu Near.
sl.StartWithWindows=Zaženi Near ob prijavi v Windows
sl.InstallingUsbip=Nameščanje gonilnikov USB usbip-win2...
sl.StartingService=Zaganjanje storitve Near Bluetooth Service...
sl.StopFailed=Storitve Near ni bilo mogoče ustaviti (koda %1). Znova zaženite Windows in ponovno zaženite ta namestitveni program.
sl.UsbipCheckFailed=Namestitveni program ni mogel preveriti gonilnikov USB usbip-win2 (koda %1). Znova zaženite Windows in ponovno zaženite ta namestitveni program.
sl.UsbipFailed=Gonilnikov USB usbip-win2 ni bilo mogoče namestiti (koda %1). Near jih potrebuje: namestite usbip-win2 s strani github.com/vadimgrn/usbip-win2 in Near ga bo zaznal sam.
sl.ServiceFailed=Storitve Near Bluetooth Service ni bilo mogoče nastaviti (koda %1). Vaš vmesnik Bluetooth spet uporablja lastni gonilnik sistema Windows. Ponovno zaženite ta namestitveni program in poskusite znova.
sl.ServiceFailedRestart=Storitve Near Bluetooth Service ni bilo mogoče nastaviti (koda %1). Znova zaženite Windows, da dobite vmesnik Bluetooth nazaj, nato ponovno zaženite ta namestitveni program.
sl.ServiceFailedStuck=Storitve Near Bluetooth Service ni bilo mogoče nastaviti (koda %1), vmesnika Bluetooth pa ni bilo mogoče vrniti lastnemu gonilniku sistema Windows. Kot skrbnik v mapi %2 zaženite "NearService.exe --restore-native", nato ponovno zaženite ta namestitveni program.
sl.WebView2Missing=Near potrebuje Microsoft Edge WebView2 Runtime, ki v tem računalniku ni nameščen. Namestite ga s strani %1, nato ponovno zaženite ta namestitveni program.%n%nŽelite zdaj odpreti stran za prenos?
sl.RestoreLater=Znova zaženite Windows, da vmesnik Bluetooth vrnete lastnemu gonilniku sistema Windows.
sl.UninstallFailed=Near ni mogel vrniti vmesnika Bluetooth lastnemu gonilniku sistema Windows (koda %1), zato ni bil odstranjen. Znova zaženite Windows in ponovno odstranite Near.
sl.RemoveSettings=Želite odstraniti tudi nastavitve programa Near?%n%nIzberite Ne, če jih želite obdržati za morebitno ponovno namestitev.
sv.StartWithWindows=Starta Near när jag loggar in i Windows
sv.InstallingUsbip=Installerar USB-drivrutinerna från usbip-win2...
sv.StartingService=Startar Near Bluetooth Service...
sv.StopFailed=Near-tjänsten kunde inte stoppas (kod %1). Starta om Windows och kör installationsprogrammet igen.
sv.UsbipCheckFailed=Installationsprogrammet kunde inte kontrollera USB-drivrutinerna från usbip-win2 (kod %1). Starta om Windows och kör installationsprogrammet igen.
sv.UsbipFailed=USB-drivrutinerna från usbip-win2 kunde inte installeras (kod %1). Near behöver dem: installera usbip-win2 från github.com/vadimgrn/usbip-win2 så hittar Near det själv.
sv.ServiceFailed=Near Bluetooth Service kunde inte konfigureras (kod %1). Din Bluetooth-adapter använder Windows egen drivrutin igen. Kör installationsprogrammet igen för att försöka på nytt.
sv.ServiceFailedRestart=Near Bluetooth Service kunde inte konfigureras (kod %1). Starta om Windows för att få tillbaka din Bluetooth-adapter och kör sedan installationsprogrammet igen.
sv.ServiceFailedStuck=Near Bluetooth Service kunde inte konfigureras (kod %1), och din Bluetooth-adapter kunde inte lämnas tillbaka till Windows egen drivrutin. Kör "NearService.exe --restore-native" som administratör i %2 och kör sedan installationsprogrammet igen.
sv.WebView2Missing=Near behöver Microsoft Edge WebView2 Runtime, som inte är installerat på den här datorn. Installera det från %1 och kör sedan installationsprogrammet igen.%n%nVill du öppna nedladdningssidan nu?
sv.RestoreLater=Starta om Windows för att lämna tillbaka din Bluetooth-adapter till Windows egen drivrutin.
sv.UninstallFailed=Near kunde inte lämna tillbaka din Bluetooth-adapter till Windows egen drivrutin (kod %1), så Near togs inte bort. Starta om Windows och avinstallera Near igen.
sv.RemoveSettings=Vill du även ta bort dina Near-inställningar?%n%nVälj Nej för att behålla dem om du installerar Near igen.
ta.StartWithWindows=Windows-இல் உள்நுழையும்போது Near-ஐத் தொடங்கு
ta.InstallingUsbip=usbip-win2 USB இயக்கிகள் நிறுவப்படுகின்றன...
ta.StartingService=Near Bluetooth Service தொடங்கப்படுகிறது...
ta.StopFailed=Near சேவையை நிறுத்த முடியவில்லை (குறியீடு %1). Windows-ஐ மறுதொடக்கம் செய்து இந்த நிறுவியை மீண்டும் இயக்கவும்.
ta.UsbipCheckFailed=usbip-win2 USB இயக்கிகளை நிறுவியால் சரிபார்க்க முடியவில்லை (குறியீடு %1). Windows-ஐ மறுதொடக்கம் செய்து இந்த நிறுவியை மீண்டும் இயக்கவும்.
ta.UsbipFailed=usbip-win2 USB இயக்கிகளை நிறுவ முடியவில்லை (குறியீடு %1). Near-க்கு அவை தேவை: github.com/vadimgrn/usbip-win2 இலிருந்து usbip-win2-ஐ நிறுவுங்கள், Near அதைத் தானாகக் கண்டறியும்.
ta.ServiceFailed=Near Bluetooth Service-ஐ அமைக்க முடியவில்லை (குறியீடு %1). உங்கள் Bluetooth அடாப்டர் மீண்டும் Windows-இன் சொந்த இயக்கியைப் பயன்படுத்துகிறது. மீண்டும் முயல இந்த நிறுவியை மீண்டும் இயக்கவும்.
ta.ServiceFailedRestart=Near Bluetooth Service-ஐ அமைக்க முடியவில்லை (குறியீடு %1). உங்கள் Bluetooth அடாப்டரைத் திரும்பப் பெற Windows-ஐ மறுதொடக்கம் செய்து, பின்னர் இந்த நிறுவியை மீண்டும் இயக்கவும்.
ta.ServiceFailedStuck=Near Bluetooth Service-ஐ அமைக்க முடியவில்லை (குறியீடு %1), உங்கள் Bluetooth அடாப்டரை Windows-இன் சொந்த இயக்கிக்குத் திருப்பித் தரவும் முடியவில்லை. %2 கோப்புறையில் "NearService.exe --restore-native" ஐ நிர்வாகியாக இயக்கி, பின்னர் இந்த நிறுவியை மீண்டும் இயக்கவும்.
ta.WebView2Missing=Near-க்கு Microsoft Edge WebView2 Runtime தேவை, அது இந்தக் கணினியில் நிறுவப்படவில்லை. அதை %1 இலிருந்து நிறுவி, பின்னர் இந்த நிறுவியை மீண்டும் இயக்கவும்.%n%nபதிவிறக்கப் பக்கத்தை இப்போது திறக்கவா?
ta.RestoreLater=உங்கள் Bluetooth அடாப்டரை Windows-இன் சொந்த இயக்கிக்குத் திருப்பித் தர Windows-ஐ மறுதொடக்கம் செய்யவும்.
ta.UninstallFailed=உங்கள் Bluetooth அடாப்டரை Windows-இன் சொந்த இயக்கிக்கு Near-ஆல் திருப்பித் தர முடியவில்லை (குறியீடு %1), எனவே Near அகற்றப்படவில்லை. Windows-ஐ மறுதொடக்கம் செய்து Near-ஐ மீண்டும் நிறுவல் நீக்கவும்.
ta.RemoveSettings=உங்கள் Near அமைப்புகளையும் அகற்றவா?%n%nNear-ஐ மீண்டும் நிறுவினால் பயன்படுத்த அவற்றை வைத்திருக்க "இல்லை" என்பதைத் தேர்வுசெய்யவும்.
th.StartWithWindows=เปิด Near เมื่อฉันลงชื่อเข้าใช้ Windows
th.InstallingUsbip=กำลังติดตั้งไดรเวอร์ USB ของ usbip-win2...
th.StartingService=กำลังเริ่ม Near Bluetooth Service...
th.StopFailed=ไม่สามารถหยุดบริการของ Near ได้ (รหัส %1) โปรดรีสตาร์ต Windows แล้วเรียกใช้โปรแกรมติดตั้งนี้อีกครั้ง
th.UsbipCheckFailed=โปรแกรมติดตั้งไม่สามารถตรวจสอบไดรเวอร์ USB ของ usbip-win2 ได้ (รหัส %1) โปรดรีสตาร์ต Windows แล้วเรียกใช้โปรแกรมติดตั้งนี้อีกครั้ง
th.UsbipFailed=ไม่สามารถติดตั้งไดรเวอร์ USB ของ usbip-win2 ได้ (รหัส %1) Near ต้องใช้ไดรเวอร์เหล่านี้ โปรดติดตั้ง usbip-win2 จาก github.com/vadimgrn/usbip-win2 แล้ว Near จะตรวจพบเอง
th.ServiceFailed=ไม่สามารถตั้งค่า Near Bluetooth Service ได้ (รหัส %1) อะแดปเตอร์ Bluetooth ของคุณกลับไปใช้ไดรเวอร์ของ Windows แล้ว โปรดเรียกใช้โปรแกรมติดตั้งนี้อีกครั้งเพื่อลองใหม่
th.ServiceFailedRestart=ไม่สามารถตั้งค่า Near Bluetooth Service ได้ (รหัส %1) โปรดรีสตาร์ต Windows เพื่อให้ได้อะแดปเตอร์ Bluetooth คืน แล้วเรียกใช้โปรแกรมติดตั้งนี้อีกครั้ง
th.ServiceFailedStuck=ไม่สามารถตั้งค่า Near Bluetooth Service ได้ (รหัส %1) และไม่สามารถคืนอะแดปเตอร์ Bluetooth ให้ไดรเวอร์ของ Windows ได้ โปรดเรียกใช้ "NearService.exe --restore-native" ในฐานะผู้ดูแลระบบในโฟลเดอร์ %2 แล้วเรียกใช้โปรแกรมติดตั้งนี้อีกครั้ง
th.WebView2Missing=Near ต้องใช้ Microsoft Edge WebView2 Runtime ซึ่งยังไม่ได้ติดตั้งในพีซีเครื่องนี้ โปรดติดตั้งจาก %1 แล้วเรียกใช้โปรแกรมติดตั้งนี้อีกครั้ง%n%nเปิดหน้าดาวน์โหลดตอนนี้หรือไม่
th.RestoreLater=โปรดรีสตาร์ต Windows เพื่อคืนอะแดปเตอร์ Bluetooth ให้ไดรเวอร์ของ Windows
th.UninstallFailed=Near ไม่สามารถคืนอะแดปเตอร์ Bluetooth ให้ไดรเวอร์ของ Windows ได้ (รหัส %1) จึงยังไม่ได้ถอนการติดตั้ง Near โปรดรีสตาร์ต Windows แล้วถอนการติดตั้ง Near อีกครั้ง
th.RemoveSettings=ลบการตั้งค่า Near ของคุณด้วยหรือไม่%n%nเลือก "ไม่" เพื่อเก็บไว้ในกรณีที่คุณติดตั้ง Near อีกครั้ง
tr.StartWithWindows=Windows'ta oturum açtığımda Near'ı başlat
tr.InstallingUsbip=usbip-win2 USB sürücüleri yükleniyor...
tr.StartingService=Near Bluetooth Service başlatılıyor...
tr.StopFailed=Near hizmeti durdurulamadı (kod %1). Windows'u yeniden başlatın ve bu kurulumu yeniden çalıştırın.
tr.UsbipCheckFailed=Kurulum, usbip-win2 USB sürücülerini denetleyemedi (kod %1). Windows'u yeniden başlatın ve bu kurulumu yeniden çalıştırın.
tr.UsbipFailed=usbip-win2 USB sürücüleri yüklenemedi (kod %1). Near'ın bunlara ihtiyacı var: usbip-win2'yi github.com/vadimgrn/usbip-win2 adresinden yükleyin, Near onu kendiliğinden algılar.
tr.ServiceFailed=Near Bluetooth Service ayarlanamadı (kod %1). Bluetooth bağdaştırıcınız yeniden Windows'un kendi sürücüsünü kullanıyor. Yeniden denemek için bu kurulumu tekrar çalıştırın.
tr.ServiceFailedRestart=Near Bluetooth Service ayarlanamadı (kod %1). Bluetooth bağdaştırıcınızı geri almak için Windows'u yeniden başlatın, ardından bu kurulumu tekrar çalıştırın.
tr.ServiceFailedStuck=Near Bluetooth Service ayarlanamadı (kod %1) ve Bluetooth bağdaştırıcınız Windows'un kendi sürücüsüne geri verilemedi. %2 klasöründe "NearService.exe --restore-native" komutunu yönetici olarak çalıştırın, ardından bu kurulumu tekrar çalıştırın.
tr.WebView2Missing=Near, bu bilgisayarda yüklü olmayan Microsoft Edge WebView2 Runtime'a ihtiyaç duyar. Onu %1 adresinden yükleyin, ardından bu kurulumu tekrar çalıştırın.%n%nİndirme sayfası şimdi açılsın mı?
tr.RestoreLater=Bluetooth bağdaştırıcınızı Windows'un kendi sürücüsüne geri vermek için Windows'u yeniden başlatın.
tr.UninstallFailed=Near, Bluetooth bağdaştırıcınızı Windows'un kendi sürücüsüne geri veremedi (kod %1), bu yüzden Near kaldırılmadı. Windows'u yeniden başlatın ve Near'ı yeniden kaldırın.
tr.RemoveSettings=Near ayarlarınız da kaldırılsın mı?%n%nNear'ı yeniden yüklerseniz kullanmak üzere saklamak için Hayır'ı seçin.
uk.StartWithWindows=Запускати Near під час входу у Windows
uk.InstallingUsbip=Встановлення USB-драйверів usbip-win2...
uk.StartingService=Запуск служби Near Bluetooth Service...
uk.StopFailed=Не вдалося зупинити службу Near (код %1). Перезавантажте Windows і знову запустіть цю програму встановлення.
uk.UsbipCheckFailed=Програмі встановлення не вдалося перевірити USB-драйвери usbip-win2 (код %1). Перезавантажте Windows і знову запустіть цю програму встановлення.
uk.UsbipFailed=Не вдалося встановити USB-драйвери usbip-win2 (код %1). Вони потрібні Near: встановіть usbip-win2 з github.com/vadimgrn/usbip-win2, і Near сам його знайде.
uk.ServiceFailed=Не вдалося налаштувати службу Near Bluetooth Service (код %1). Ваш Bluetooth-адаптер знову працює зі стандартним драйвером Windows. Запустіть цю програму встановлення ще раз, щоб повторити спробу.
uk.ServiceFailedRestart=Не вдалося налаштувати службу Near Bluetooth Service (код %1). Перезавантажте Windows, щоб повернути Bluetooth-адаптер, а потім знову запустіть цю програму встановлення.
uk.ServiceFailedStuck=Не вдалося налаштувати службу Near Bluetooth Service (код %1) і повернути Bluetooth-адаптер стандартному драйверу Windows. Запустіть "NearService.exe --restore-native" від імені адміністратора в папці %2, а потім знову запустіть цю програму встановлення.
uk.WebView2Missing=Для Near потрібне середовище Microsoft Edge WebView2 Runtime, яке не встановлено на цьому комп'ютері. Встановіть його з %1, а потім знову запустіть цю програму встановлення.%n%nВідкрити сторінку завантаження зараз?
uk.RestoreLater=Перезавантажте Windows, щоб повернути Bluetooth-адаптер стандартному драйверу Windows.
uk.UninstallFailed=Near не вдалося повернути Bluetooth-адаптер стандартному драйверу Windows (код %1), тому Near не видалено. Перезавантажте Windows і знову видаліть Near.
uk.RemoveSettings=Видалити також налаштування Near?%n%nВиберіть «Ні», щоб зберегти їх на випадок повторного встановлення Near.

[Tasks]
; Fresh installs only: on an update, Near's own "Start with Windows" switch keeps the choice.
Name: "startup"; Description: "{cm:StartWithWindows}"; Check: not IsUpgrade
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#BundleDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs
; Run from {tmp} before the files are replaced, to stop the service of an earlier copy wherever it lives.
Source: "{#BundleDir}\NearService.exe"; DestName: "NearService-setup.exe"; Flags: dontcopy
Source: "{#UsbipSetup}"; Flags: dontcopy

[InstallDelete]
; Models dropped from a release would otherwise stay behind after an update.
Type: filesandordirs; Name: "{app}\models"

[UninstallDelete]
; The service's logs. Not reached when the uninstall stops because the adapter could not be given back.
Type: filesandordirs; Name: "{commonappdata}\Near"

[Icons]
; The same ID Near sets on itself, so its Windows notifications carry Near's name and icon.
Name: "{autoprograms}\Near"; Filename: "{app}\Near.exe"; AppUserModelID: "Near.App"
Name: "{autodesktop}\Near"; Filename: "{app}\Near.exe"; AppUserModelID: "Near.App"; Tasks: desktopicon

[Run]
; Near registers its own start at sign-in for the signed-in user, the same way its "Start with Windows" switch does.
Filename: "{app}\Near.exe"; Parameters: "--register-startup"; Flags: runhidden runasoriginaluser waituntilterminated; Tasks: startup
Filename: "{app}\Near.exe"; Description: "{cm:LaunchProgram,Near}"; Flags: nowait postinstall skipifsilent runasoriginaluser
; postinstall: after the service was set up at ssPostInstall. Never shown, as the check is false on interactive installs.
Filename: "{app}\Near.exe"; Flags: nowait postinstall runasoriginaluser; Check: RelaunchAfterSilentInstall

[Code]
const
  // Expanded at run time: the AppId's leading "{{" is one "{" in the registry.
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#SetupSetting("AppId")}_is1';

var
  RestartNeeded: Boolean;
  UsbipMissing: Boolean;
  // The old service was stopped with the adapter on its USB driver, and the new one isn't installed yet.
  ServiceDown: Boolean;
  UninstallRestartNeeded: Boolean;
  RemoveSettings: Boolean;

function IsUpgrade: Boolean;
begin
  Result := RegKeyExists(HKLM, ExpandConstant(UninstallKey));
end;

function GetCurrentProcessId: Cardinal; external 'GetCurrentProcessId@kernel32.dll stdcall';
function ProcessIdToSessionId(ProcessId: Cardinal; var SessionId: Cardinal): Integer; external 'ProcessIdToSessionId@kernel32.dll stdcall';

// Near.exe processes running in every session (Session < 0) or in one; -1 when WMI cannot tell.
function CountNear(Session: Integer): Integer;
var
  Locator, Wmi, Found: Variant;
  Query: String;
begin
  Result := -1;
  Query := 'SELECT ProcessId FROM Win32_Process WHERE Name = ''Near.exe''';
  if Session >= 0 then
    Query := Query + ' AND SessionId = ' + IntToStr(Session);
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Wmi := Locator.ConnectServer('.', 'root\CIMV2');
    Found := Wmi.ExecQuery(Query);
    Result := Found.Count;
  except
    Log('Near.exe processes not counted: ' + GetExceptionMessage);
  end;
end;

// Near 2.1.0 and later know --quit and --unregister-startup; an older Near.exe would start on them instead.
function KnowsSetupSwitches(const NearExe: String): Boolean;
var
  Version: Int64;
begin
  Result := GetPackedVersion(NearExe, Version) and (ComparePackedVersion(Version, PackVersionComponents(2, 1, 0, 0)) >= 0);
end;

// Asks Near to quit cleanly (it restores a lowered volume, stops the mic and saves its log), then kills what is left:
// copies in other sessions, a Near.exe too old for --quit, or one that did not quit in time.
procedure CloseNear(const NearExe: String);
var
  Code, Waited: Integer;
  Session: Cardinal;
  Started: Boolean;
begin
  if CountNear(-1) = 0 then
    Exit;
  if KnowsSetupSwitches(NearExe) and (ProcessIdToSessionId(GetCurrentProcessId, Session) <> 0) then
  begin
    try
      // As the signed-in user, who owns the Near it signals. The uninstaller cannot do that: same session, elevated.
      if IsUninstaller then
        Started := Exec(NearExe, '--quit', '', SW_HIDE, ewNoWait, Code)
      else
        Started := ExecAsOriginalUser(NearExe, '--quit', '', SW_HIDE, ewNoWait, Code);
    except
      Started := False;
    end;
    // --quit gives up after 5 s and is itself counted until it exits. When WMI fails, this waits the full time.
    Waited := 0;
    while Started and (Waited < 8000) and (CountNear(Session) <> 0) do
    begin
      Sleep(250);
      Waited := Waited + 250;
    end;
    Log(Format('Near asked to quit (started %d), waited %d ms', [Ord(Started), Waited]));
  end;
  if CountNear(-1) <> 0 then
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM Near.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

function HasWebView2(RootKey: Integer): Boolean;
var
  Version: String;
begin
  Result := RegQueryStringValue(RootKey, 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version)
    and (Version <> '') and (Version <> '0.0.0.0');
end;

function InitializeSetup: Boolean;
var
  Code: Integer;
begin
  // Near's window is WebView2. Windows 11 and updated Windows 10 have it; LTSC and trimmed images may not.
  Result := HasWebView2(HKLM32) or HasWebView2(HKLM64) or HasWebView2(HKCU);
  if Result then
    Exit;
  Log('The WebView2 Runtime is not installed');
  if SuppressibleMsgBox(FmtMessage(CustomMessage('WebView2Missing'), ['{#WebView2Url}']), mbError, MB_YESNO, IDNO) = IDYES then
  try
    ShellExecAsOriginalUser('open', '{#WebView2Url}', '', '', SW_SHOWNORMAL, ewNoWait, Code);
  except
    Log('Download page not opened: ' + GetExceptionMessage);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
  OldDir: String;
begin
  Result := '';
  // Before anything stops: a setup that cannot go on leaves Near and its service running. The new service binary
  // answers --usbip-status: 0 ready, 2 installed with its driver loading after a restart, 1 not installed.
  ExtractTemporaryFile('NearService-setup.exe');
  if not Exec(ExpandConstant('{tmp}\NearService-setup.exe'), '--usbip-status', '', SW_HIDE, ewWaitUntilTerminated, Code)
    or ((Code <> 0) and (Code <> 1) and (Code <> 2)) then
  begin
    Result := FmtMessage(CustomMessage('UsbipCheckFailed'), [IntToStr(Code)]);
    Exit;
  end;
  Log(Format('usbip-win2 status %d', [Code]));
  UsbipMissing := Code = 1;
  // The service waits for the restart and starts on its own after it.
  if Code = 2 then
    RestartNeeded := True;
  // The running Near is the one in the folder of the install being updated.
  if not RegQueryStringValue(HKLM, ExpandConstant(UninstallKey), 'Inno Setup: App Path', OldDir) then
    OldDir := ExpandConstant('{app}');
  CloseNear(AddBackslash(OldDir) + 'Near.exe');
  // Keeps the adapter on its USB driver while stopped, so the new service takes it straight back.
  if not Exec(ExpandConstant('{tmp}\NearService-setup.exe'), '--stop', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    Result := FmtMessage(CustomMessage('StopFailed'), [IntToStr(Code)])
  else
    ServiceDown := True;
end;

// Setup ended before the new service was installed (a copy error, or the user cancelled): the stopped service starts
// again so the adapter isn't left without a driver.
procedure DeinitializeSetup;
var
  Code: Integer;
begin
  if ServiceDown then
  begin
    Exec(ExpandConstant('{sys}\sc.exe'), 'start NearService', '', SW_HIDE, ewWaitUntilTerminated, Code);
    Log(Format('Setup did not finish: sc start NearService: %d', [Code]));
  end;
end;

// The old service was stopped with the adapter on its USB driver: without a working new service, Windows' own driver
// must get it back, or the PC has no Bluetooth.
procedure ServiceFailed(InstallCode: Integer);
var
  Service, Message: String;
  Code: Integer;
begin
  Service := ExpandConstant('{app}\NearService.exe');
  Exec(Service, '--stop', '', SW_HIDE, ewWaitUntilTerminated, Code);
  if not Exec(Service, '--restore-native', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := 1;
  case Code of
    0: Message := FmtMessage(CustomMessage('ServiceFailed'), [IntToStr(InstallCode)]);
    3: Message := FmtMessage(CustomMessage('ServiceFailedRestart'), [IntToStr(InstallCode)]);
  else
    Message := FmtMessage(CustomMessage('ServiceFailedStuck'), [IntToStr(InstallCode), ExpandConstant('{app}')]);
  end;
  Log(Message);
  SuppressibleMsgBox(Message, mbError, MB_OK, IDOK);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
  Params: String;
begin
  // At ssInstall, not ssPostInstall: Setup asks NeedRestart before ssPostInstall. Its installer always asks for a
  // restart (AlwaysRestart), reported as 3010. Only its tools and drivers: no GUI, so no desktop icon or Start menu
  // entry (its Visual C++ runtime task stays on).
  if (CurStep = ssInstall) and UsbipMissing then
  begin
    WizardForm.StatusLabel.Caption := CustomMessage('InstallingUsbip');
    ExtractTemporaryFile('{#UsbipName}');
    if Exec(ExpandConstant('{tmp}\{#UsbipName}'), '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /RESTARTEXITCODE=3010 /COMPONENTS="main,client"', '', SW_HIDE, ewWaitUntilTerminated, Code) and ((Code = 0) or (Code = 3010)) then
      RestartNeeded := RestartNeeded or (Code = 3010)
    else
      SuppressibleMsgBox(FmtMessage(CustomMessage('UsbipFailed'), [IntToStr(Code)]), mbError, MB_OK, IDOK);
  end;
  if CurStep <> ssPostInstall then
    Exit;
  WizardForm.StatusLabel.Caption := CustomMessage('StartingService');
  Params := '--install';
  // usbip-win2's drivers load after the restart; the service starts on its own then.
  if RestartNeeded then
    Params := Params + ' --no-start';
  ServiceDown := False;
  if not Exec(ExpandConstant('{app}\NearService.exe'), Params, '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    ServiceFailed(Code);
end;

function NeedRestart: Boolean;
begin
  Result := RestartNeeded;
end;

// Near updates itself with /SILENT and is started again for the signed-in user; /NORELAUNCH leaves it closed.
function RelaunchAfterSilentInstall: Boolean;
var
  I: Integer;
begin
  Result := WizardSilent;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), '/NORELAUNCH') = 0 then
      Result := False;
end;

// Every loaded profile, not only the account that elevated: each user who turned on "Start with Windows" has one.
procedure RemoveRunValues;
var
  Users: TArrayOfString;
  I: Integer;
  Key, Command: String;
begin
  if not RegGetSubkeyNames(HKU, '', Users) then
    Exit;
  for I := 0 to GetArrayLength(Users) - 1 do
  begin
    Key := Users[I] + '\{#RunKey}';
    if RegQueryStringValue(HKU, Key, 'Near', Command) and (Pos(Lowercase(ExpandConstant('{app}')), Lowercase(Command)) > 0) then
      RegDeleteValue(HKU, Key, 'Near');
  end;
end;

// True only when the uninstaller runs as this session's signed-in user, so elevation under another admin keeps their settings.
function IsSignedInUser: Boolean;
var
  Code: Integer;
begin
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "try { ' +
    '$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; ' +
    '$sid = (Get-Process -Id $PID).SessionId; ' +
    '$sids = @(Get-CimInstance Win32_Process -Filter (''SessionId='' + $sid) -ErrorAction Stop | ' +
    'Where-Object Name -eq ''explorer.exe'' | ' +
    'ForEach-Object { $r = Invoke-CimMethod -InputObject $_ -MethodName GetOwnerSid -ErrorAction Stop; if ($r.ReturnValue -eq 0 -and $r.Sid) { $r.Sid } } | ' +
    'Select-Object -Unique); ' +
    'if ($sids.Count -eq 1 -and $sids[0] -eq $me) { exit 0 } } catch {} exit 1"',
    '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  Log(Format('Uninstaller matches signed-in user: %d (code %d)', [Ord(Result), Code]));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
  NearExe, Service, Message: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    if RemoveSettings then
    begin
      // Settings, logs, downloaded updates and the notification icon.
      DelTree(ExpandConstant('{localappdata}\Near'), True, True, True);
      RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\AppUserModelId\Near.App');
    end;
    Exit;
  end;
  if CurUninstallStep <> usUninstall then
    Exit;
  NearExe := ExpandConstant('{app}\Near.exe');
  CloseNear(NearExe);
  // Stops the service, gives the adapter back to Windows' driver and deletes the service. usbip-win2 stays.
  // 0: done; 3: done, the driver comes back after a restart; else nothing was undone and NearService.exe must stay
  // for a retry, so the uninstall stops here, before any file is removed.
  Service := ExpandConstant('{app}\NearService.exe');
  if FileExists(Service) then
  begin
    // A launch error (a Win32 code) never reads as an exit code.
    if not Exec(Service, '--uninstall', '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Code := -Code;
    Log(Format('NearService.exe --uninstall: %d', [Code]));
    if Code = 3 then
    begin
      UninstallRestartNeeded := True;
      SuppressibleMsgBox(CustomMessage('RestoreLater'), mbInformation, MB_OK, IDOK);
    end
    else if Code <> 0 then
    begin
      Message := FmtMessage(CustomMessage('UninstallFailed'), [IntToStr(Code)]);
      Log(Message);
      SuppressibleMsgBox(Message, mbCriticalError, MB_OK, IDOK);
      Abort;
    end;
  end;
  // Every user's logon task (\Near startup (<SID>), in the root folder); the elevated uninstaller sees them all.
  Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "Get-ScheduledTask -TaskPath ''\'' -TaskName ''Near startup (*'' ' +
    '-ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false"',
    '', SW_HIDE, ewWaitUntilTerminated, Code);
  Log(Format('Logon tasks removed: %d', [Code]));
  RemoveRunValues;
  // Silent uninstalls and elevation under another account keep settings.
  if (not UninstallSilent) and IsSignedInUser then
    RemoveSettings := MsgBox(FmtMessage(CustomMessage('RemoveSettings'), []), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES;
end;

function UninstallNeedRestart: Boolean;
begin
  Result := UninstallRestartNeeded;
end;
