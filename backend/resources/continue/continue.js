// "Continue on your own device" (T-327). Served as /continue/continue.js —
// the page has no inline script (CSP). Every string comes from COPY and is
// written with textContent only. The password is held in this page's memory
// only; nothing is written to web storage. It is shown again on request
// (GET /api/v1/me/sync/password) and copied to the clipboard automatically
// when revealed, so a long password never has to be typed or memorised.
(function () {
  "use strict";

  var COPY = {
    en: {
      title: "Continue on your own device",
      lede: "Keep practicing the same cards in Anki on your computer or phone. Your progress syncs with your school's own server.",
      signInLede: "Sign in with the login and password you use for practice.",
      loginUser: "Your login",
      loginPw: "Password",
      signIn: "Sign in",
      badLogin: "That login or password didn't work. Check with your teacher.",
      tryAgain: "Something went wrong. Please try again.",
      tooMany: "You made several new passwords just now. Please wait an hour and try again.",
      notStudent: "This page is for students. Sign in with a student login.",
      notEnabled: "Your school hasn't turned on device sync yet. Ask your teacher.",
      yourAccount: "Your sync details",
      serverUrl: "Sync server address",
      username: "Sync username",
      password: "Sync password",
      pwNone: "You don't have a sync password yet.",
      pwSet: "You already made a sync password. You can show it again here, or make a new one.",
      pwMake: "Create my sync password",
      pwNew: "Make a new password",
      pwHint: "Your password is saved for you — you can show it again on this page whenever you're signed in. A new password signs your other devices out until you type it there.",
      pwShow: "Show my password",
      copyAll: "Copy sign-in details",
      copiedAll: "Sign-in details copied",
      pwCopied: "Password copied to the clipboard.",
      pwCopyManually: "Tap Copy to copy the password.",
      confirmNew: "Make a new password? Your other devices will need the new one.",
      copy: "Copy",
      copied: "Copied",
      setup: "Set up Anki",
      osDesktop: "Computer",
      osAndroid: "Android",
      osIos: "iPhone / iPad",
      oneDevice: "Use one device at a time: close your practice tab before you sync on your phone or computer, and sync again when you finish.",
      steps: {
        desktop: [
          "Install Anki on your computer (it is free).",
          "Open Anki and go to Tools → Preferences → Syncing (on a Mac: Anki → Settings → Syncing).",
          "In “Self-hosted sync server”, paste the sync server address from above.",
          "Close the settings and press Sync. Anki shows an “Account Required” box that asks you to sign up for an account. Do not sign up: you already have a sync account from your school. Type your sync username in “Email:” and your sync password in “Password:”.",
          "On the first sync Anki calls your school's server “AnkiWeb”. If it asks “Download from AnkiWeb?”, say Yes. If it asks you to choose, pick “Download from AnkiWeb”: those are your class cards. Do not pick “Upload to AnkiWeb”: it would replace your class cards on the school's server with the cards on this computer.",
        ],
        android: [
          "Install AnkiDroid from Google Play (it is free).",
          "Open AnkiDroid and go to Settings → Sync → Custom sync server.",
          "Paste the sync server address from above into “Sync url” and turn it on.",
          "Go back and tap the sync button. AnkiDroid shows a “Log in to AnkiWeb” box even though it will use your school's server. That is normal. Put your sync username in “Email address” and your sync password in “Password”.",
          "On the first sync AnkiDroid asks which collection to keep and calls your school's server “AnkiWeb”. Choose “AnkiWeb”: those are your class cards. Do not choose the option for this phone: on a new phone it would replace your class cards on the school's server with the phone's empty collection.",
        ],
        ios: [
          "Install AnkiMobile from the App Store.",
          "Open AnkiMobile and go to Settings → Syncing → Custom server.",
          "Paste the sync server address from above.",
          "Tap Sync and sign in with your sync username and password.",
          "If AnkiMobile asks which copy to keep, choose “Download”.",
        ],
      },
    },
    he: {
      title: "ממשיכים במכשיר שלך",
      lede: "אפשר להמשיך לתרגל את אותם כרטיסים ב-Anki במחשב או בטלפון. ההתקדמות שלך מסתנכרנת עם השרת של בית הספר.",
      signInLede: "התחברו עם שם המשתמש והסיסמה שבהם אתם מתרגלים.",
      loginUser: "שם משתמש",
      loginPw: "סיסמה",
      signIn: "התחברות",
      badLogin: "שם המשתמש או הסיסמה לא נכונים. כדאי לבדוק עם המורה.",
      tryAgain: "משהו השתבש. נסו שוב.",
      tooMany: "יצרת כמה סיסמאות חדשות ממש עכשיו. המתינו שעה ונסו שוב.",
      notStudent: "הדף הזה מיועד לתלמידים. התחברו עם חשבון תלמיד.",
      notEnabled: "בית הספר עוד לא הפעיל סנכרון למכשירים. אפשר לשאול את המורה.",
      yourAccount: "פרטי הסנכרון שלך",
      serverUrl: "כתובת שרת הסנכרון",
      username: "שם משתמש לסנכרון",
      password: "סיסמת סנכרון",
      pwNone: "עדיין אין לך סיסמת סנכרון.",
      pwSet: "כבר יצרת סיסמת סנכרון. אפשר להציג אותה כאן שוב, או ליצור חדשה.",
      pwMake: "יצירת סיסמת סנכרון",
      pwNew: "יצירת סיסמה חדשה",
      pwHint: "הסיסמה נשמרת בשבילך — אפשר להציג אותה שוב בדף הזה בכל פעם שאתם מחוברים. סיסמה חדשה מנתקת את המכשירים האחרים עד שתקלידו אותה בהם.",
      pwShow: "הצגת הסיסמה שלי",
      copyAll: "העתקת פרטי ההתחברות",
      copiedAll: "פרטי ההתחברות הועתקו",
      pwCopied: "הסיסמה הועתקה ללוח.",
      pwCopyManually: "הקישו על העתקה כדי להעתיק את הסיסמה.",
      confirmNew: "ליצור סיסמה חדשה? המכשירים האחרים יצטרכו את הסיסמה החדשה.",
      copy: "העתקה",
      copied: "הועתק",
      setup: "הגדרת Anki",
      osDesktop: "מחשב",
      osAndroid: "אנדרואיד",
      osIos: "אייפון / אייפד",
      oneDevice: "משתמשים במכשיר אחד בכל פעם: סגרו את לשונית התרגול לפני סנכרון בטלפון או במחשב, וסנכרנו שוב בסיום.",
      steps: {
        desktop: [
          "התקינו את Anki במחשב (חינם).",
          "פתחו את Anki ועברו אל Tools ← Preferences ← Syncing (במק: Anki ← Settings ← Syncing).",
          "בשדה “Self-hosted sync server” הדביקו את כתובת שרת הסנכרון שלמעלה.",
          "סגרו את ההגדרות ולחצו על Sync. Anki מציג חלון “Account Required” שמבקש להירשם לחשבון. אל תירשמו: כבר יש לכם חשבון סנכרון מבית הספר. הקלידו את שם המשתמש לסנכרון בשדה “Email:” ואת סיסמת הסנכרון בשדה “Password:”.",
          "בסנכרון הראשון Anki קורא לשרת של בית הספר “AnkiWeb”. אם הוא שואל “Download from AnkiWeb?”, ענו Yes. אם הוא מבקש לבחור, בחרו “Download from AnkiWeb”: אלה כרטיסי הכיתה שלכם. אל תבחרו “Upload to AnkiWeb”: זה יחליף את כרטיסי הכיתה בשרת של בית הספר בכרטיסים שבמחשב הזה.",
        ],
        android: [
          "התקינו את AnkiDroid מ-Google Play (חינם).",
          "פתחו את AnkiDroid ועברו אל Settings ← Sync ← Custom sync server.",
          "הדביקו את כתובת שרת הסנכרון שלמעלה בשדה “Sync url” והפעילו.",
          "חזרו והקישו על כפתור הסנכרון. AnkiDroid מציג חלון “Log in to AnkiWeb” למרות שהוא ישתמש בשרת של בית הספר. זה תקין. הקלידו את שם המשתמש לסנכרון בשדה “Email address” ואת סיסמת הסנכרון בשדה “Password”.",
          "בסנכרון הראשון AnkiDroid שואל איזה אוסף לשמור, וקורא לשרת של בית הספר “AnkiWeb”. בחרו “AnkiWeb”: אלה כרטיסי הכיתה שלכם. אל תבחרו באפשרות של הטלפון: בטלפון חדש היא תחליף את כרטיסי הכיתה בשרת של בית הספר באוסף הריק של הטלפון.",
        ],
        ios: [
          "התקינו את AnkiMobile מה-App Store.",
          "פתחו את AnkiMobile ועברו אל Settings ← Syncing ← Custom server.",
          "הדביקו את כתובת שרת הסנכרון שלמעלה.",
          "הקישו על Sync והתחברו עם שם המשתמש והסיסמה לסנכרון.",
          "אם AnkiMobile שואל איזה עותק לשמור, בחרו “Download”.",
        ],
      },
    },
    ar: {
      title: "تابِع على جهازك",
      lede: "واصل التدرّب على البطاقات نفسها في Anki على حاسوبك أو هاتفك. يتزامن تقدّمك مع خادم مدرستك.",
      signInLede: "سجّل الدخول باسم المستخدم وكلمة المرور اللذين تتدرّب بهما.",
      loginUser: "اسم المستخدم",
      loginPw: "كلمة المرور",
      signIn: "تسجيل الدخول",
      badLogin: "اسم المستخدم أو كلمة المرور غير صحيحة. راجع معلّمك.",
      tryAgain: "حدث خطأ ما. حاول مرة أخرى.",
      tooMany: "أنشأت عدة كلمات مرور جديدة للتو. انتظر ساعة ثم حاول مرة أخرى.",
      notStudent: "هذه الصفحة مخصّصة للطلاب. سجّل الدخول بحساب طالب.",
      notEnabled: "لم تفعّل مدرستك المزامنة مع الأجهزة بعد. اسأل معلّمك.",
      yourAccount: "تفاصيل المزامنة الخاصة بك",
      serverUrl: "عنوان خادم المزامنة",
      username: "اسم مستخدم المزامنة",
      password: "كلمة مرور المزامنة",
      pwNone: "ليست لديك كلمة مرور للمزامنة بعد.",
      pwSet: "أنشأت كلمة مرور للمزامنة من قبل. يمكنك عرضها هنا مجددًا، أو إنشاء كلمة جديدة.",
      pwMake: "إنشاء كلمة مرور المزامنة",
      pwNew: "إنشاء كلمة مرور جديدة",
      pwHint: "كلمة المرور محفوظة لك — يمكنك عرضها مجددًا في هذه الصفحة متى سجّلت الدخول. كلمة المرور الجديدة تُخرج أجهزتك الأخرى حتى تكتبها فيها.",
      pwShow: "عرض كلمة المرور",
      copyAll: "نسخ تفاصيل تسجيل الدخول",
      copiedAll: "تم نسخ تفاصيل تسجيل الدخول",
      pwCopied: "تم نسخ كلمة المرور إلى الحافظة.",
      pwCopyManually: "اضغط نسخ لنسخ كلمة المرور.",
      confirmNew: "إنشاء كلمة مرور جديدة؟ ستحتاج أجهزتك الأخرى إلى الكلمة الجديدة.",
      copy: "نسخ",
      copied: "تم النسخ",
      setup: "إعداد Anki",
      osDesktop: "الحاسوب",
      osAndroid: "أندرويد",
      osIos: "آيفون / آيباد",
      oneDevice: "استخدم جهازًا واحدًا في كل مرة: أغلق تبويب التدرّب قبل المزامنة على هاتفك أو حاسوبك، وزامِن مرة أخرى عند الانتهاء.",
      steps: {
        desktop: [
          "ثبّت Anki على حاسوبك (مجاني).",
          "افتح Anki وانتقل إلى Tools ← Preferences ← Syncing (على ماك: Anki ← Settings ← Syncing).",
          "في خانة “Self-hosted sync server” الصق عنوان خادم المزامنة من الأعلى.",
          "أغلق الإعدادات واضغط Sync. يعرض Anki نافذة “Account Required” تطلب منك إنشاء حساب. لا تنشئ حسابًا: لديك حساب مزامنة من مدرستك. اكتب اسم مستخدم المزامنة في خانة “Email:” وكلمة مرور المزامنة في خانة “Password:”.",
          "في أول مزامنة يسمّي Anki خادم مدرستك “AnkiWeb”. إذا سألك “Download from AnkiWeb?” فأجب Yes. وإذا طلب منك الاختيار، فاختر “Download from AnkiWeb”: فهذه بطاقات صفّك. لا تختر “Upload to AnkiWeb”: فهذا يستبدل بطاقات صفّك على خادم المدرسة بالبطاقات الموجودة على هذا الحاسوب.",
        ],
        android: [
          "ثبّت AnkiDroid من Google Play (مجاني).",
          "افتح AnkiDroid وانتقل إلى Settings ← Sync ← Custom sync server.",
          "الصق عنوان خادم المزامنة من الأعلى في خانة “Sync url” وفعّلها.",
          "ارجع واضغط زر المزامنة. يعرض AnkiDroid نافذة “Log in to AnkiWeb” مع أنه سيستخدم خادم مدرستك. هذا طبيعي. اكتب اسم مستخدم المزامنة في خانة “Email address” وكلمة مرور المزامنة في خانة “Password”.",
          "في أول مزامنة يسألك AnkiDroid أي مجموعة تحتفظ بها، ويسمّي خادم مدرستك “AnkiWeb”. اختر “AnkiWeb”: فهذه بطاقات صفّك. لا تختر خيار الهاتف: على هاتف جديد سيستبدل بطاقات صفّك على خادم المدرسة بمجموعة الهاتف الفارغة.",
        ],
        ios: [
          "ثبّت AnkiMobile من App Store.",
          "افتح AnkiMobile وانتقل إلى Settings ← Syncing ← Custom server.",
          "الصق عنوان خادم المزامنة من الأعلى.",
          "اضغط Sync وسجّل الدخول باسم مستخدم المزامنة وكلمة مرورها.",
          "إذا سألك AnkiMobile أي نسخة تحتفظ بها، اختر “Download”.",
        ],
      },
    },
  };

  var params = new URLSearchParams(window.location.search);
  var lang = params.get("lang") || document.documentElement.lang || "en";
  if (!COPY[lang]) lang = "en";
  if (params.get("lang") && COPY[lang]) {
    document.documentElement.lang = lang;
    document.documentElement.dir = lang === "he" || lang === "ar" ? "rtl" : "ltr";
  }
  var T = COPY[lang];
  var token = null; // session token from the sign-in form (memory only)
  var state = null; // last GET /api/v1/me/sync body
  var revealed = null; // plaintext password currently on screen (memory only)

  function $(id) { return document.getElementById(id); }
  function show(id, on) { $(id).hidden = !on; }

  function applyCopy() {
    document.title = T.title + " — AnkiTov";
    var nodes = document.querySelectorAll("[data-k]");
    for (var i = 0; i < nodes.length; i++) {
      var v = T[nodes[i].getAttribute("data-k")];
      if (typeof v === "string") nodes[i].textContent = v;
    }
  }

  function detectOs() {
    var forced = params.get("os");
    if (forced && T.steps[forced]) return forced;
    var ua = navigator.userAgent || "";
    if (/Android/i.test(ua)) return "android";
    if (/iPhone|iPad|iPod/i.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1)) return "ios";
    return "desktop";
  }

  function selectOs(os) {
    var tabs = $("tabs").querySelectorAll("button[data-os]");
    for (var i = 0; i < tabs.length; i++) {
      tabs[i].setAttribute("aria-selected", tabs[i].getAttribute("data-os") === os ? "true" : "false");
    }
    var ol = $("steps");
    while (ol.firstChild) ol.removeChild(ol.firstChild);
    T.steps[os].forEach(function (s) {
      var li = document.createElement("li");
      li.textContent = s;
      ol.appendChild(li);
    });
  }

  function api(method, path, body) {
    var headers = { Accept: "application/json" };
    if (body) headers["Content-Type"] = "application/json";
    if (token) headers.Authorization = "Bearer " + token;
    return fetch(path, {
      method: method,
      headers: headers,
      credentials: "same-origin",
      cache: "no-store",
      body: body ? JSON.stringify(body) : undefined,
    });
  }

  function renderPasswordState() {
    $("pw-state").textContent = state.password_set ? T.pwSet : T.pwNone;
    $("pw-btn").textContent = state.password_set ? T.pwNew : T.pwMake;
    show("pw-show", !!state.password_set && revealed === null);
  }

  function copyText(text, done, failed) {
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () { if (failed) failed(); });
        return;
      }
    } catch (e) { /* fall through to the manual Copy button */ }
    if (failed) failed();
  }

  // Put the password on screen and try to copy it right away. The clipboard
  // may refuse (permissions, or the gesture has expired after a fetch) —
  // then the note under the buttons points at the Copy button.
  function setRevealed(pw) {
    revealed = pw;
    $("v-pw").textContent = pw;
    show("pw-row", true);
    show("pw-hint", true);
    show("pw-show", false);
    show("copy-all", true);
    show("pw-state", false);
    show("copy-note", false);
    copyText(pw, function () {
      $("copy-note").textContent = T.pwCopied;
      show("copy-note", true);
    }, function () {
      $("copy-note").textContent = T.pwCopyManually;
      show("copy-note", true);
    });
  }

  function signInDetails() {
    return T.yourAccount + "\n" +
      T.serverUrl + ": " + state.sync_url + "\n" +
      T.username + ": " + state.username + "\n" +
      T.password + ": " + revealed;
  }

  function render(body) {
    state = body;
    show("loading", false);
    show("login", false);
    if (!body.enabled) { show("off", true); return; }
    $("v-url").textContent = body.sync_url;
    $("v-user").textContent = body.username;
    renderPasswordState();
    selectOs(detectOs());
    show("ready", true);
  }

  function load() {
    return api("GET", "/api/v1/me/sync").then(function (r) {
      if (r.status === 401) { show("loading", false); show("login", true); return; }
      if (r.status === 403) { show("loading", false); show("login", true); fail("login-err", T.notStudent); return; }
      if (!r.ok) throw new Error("me/sync " + r.status);
      return r.json().then(render);
    }).catch(function () {
      show("loading", false); show("login", true); fail("login-err", T.tryAgain);
    });
  }

  function fail(id, msg) { $(id).textContent = msg; show(id, true); }

  $("login").addEventListener("submit", function (ev) {
    ev.preventDefault();
    show("login-err", false);
    var user = $("login-user").value.trim();
    var pw = $("login-pw").value;
    if (!user || !pw) { fail("login-err", T.badLogin); return; }
    api("POST", "/api/v1/auth/login", { email: user, password: pw }).then(function (r) {
      if (!r.ok) { fail("login-err", r.status === 401 || r.status === 422 ? T.badLogin : T.tryAgain); return; }
      return r.json().then(function (b) {
        token = b.token || null;
        $("login-pw").value = "";
        return load();
      });
    }).catch(function () { fail("login-err", T.tryAgain); });
  });

  $("pw-btn").addEventListener("click", function () {
    if (state && state.password_set && !window.confirm(T.confirmNew)) return;
    var btn = $("pw-btn");
    btn.disabled = true;
    show("pw-err", false);
    api("POST", "/api/v1/me/sync/password").then(function (r) {
      if (r.status === 429) { fail("pw-err", T.tooMany); return; }
      if (!r.ok) throw new Error("rotate " + r.status);
      return r.json().then(function (b) {
        state.password_set = true;
        setRevealed(b.password);
        renderPasswordState();
      });
    }).catch(function () { fail("pw-err", T.tryAgain); }).then(function () { btn.disabled = false; });
  });

  $("pw-show").addEventListener("click", function () {
    var btn = $("pw-show");
    btn.disabled = true;
    show("pw-err", false);
    api("GET", "/api/v1/me/sync/password").then(function (r) {
      if (r.status === 409) {
        // No saved password (an account from before passwords were kept):
        // the student makes a new one.
        state.password_set = false;
        revealed = null;
        renderPasswordState();
        return;
      }
      if (!r.ok) throw new Error("reveal " + r.status);
      return r.json().then(function (b) {
        state.password_set = true;
        setRevealed(b.password);
        renderPasswordState();
      });
    }).catch(function () { fail("pw-err", T.tryAgain); }).then(function () { btn.disabled = false; });
  });

  $("copy-all").addEventListener("click", function () {
    if (!state || revealed === null) return;
    var btn = $("copy-all");
    copyText(signInDetails(), function () {
      show("copy-note", false);
      btn.textContent = T.copiedAll;
      setTimeout(function () { btn.textContent = T.copyAll; }, 1500);
    }, function () {
      $("copy-note").textContent = T.pwCopyManually;
      show("copy-note", true);
    });
  });

  document.addEventListener("click", function (ev) {
    var b = ev.target.closest ? ev.target.closest("button[data-copy]") : null;
    if (b) {
      var text = $(b.getAttribute("data-copy")).textContent;
      var done = function () {
        b.textContent = T.copied;
        setTimeout(function () { b.textContent = T.copy; }, 1500);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () {});
      }
      return;
    }
    var tab = ev.target.closest ? ev.target.closest("button[data-os]") : null;
    if (tab) selectOs(tab.getAttribute("data-os"));
  });

  applyCopy();
  load();
})();
